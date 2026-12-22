//! The storage task: the app's storage commands, the background walk, and
//! the state between them.
//!
//! Everything it needs from the firmware beyond the card goes through
//! [`Host`]: event channels, the scratch in statics, the newest reader
//! request, and the sync memory loan.

use crate::book_build::{self, ReaderCacheScratch};
use crate::card::{in_one_session, in_one_session_after, BootCheck, Card};
use crate::image_decode::{CoverOutcome, IdleImageStep, IdleImageWork};
use crate::image_session::{self, ImagePass};
use crate::metadata::{self, MetadataDiscovery, ProbeOutcome};
use app_core::storage_loop::{OpenAction, OpenSequence};
use app_core::{
    book_open_outcome, AppView, LibraryEvent, PersistedAppState, ReaderSource, RenderRequest,
    StorageCommand, SyncSession, WifiSsid,
};
use embassy_time::Instant;
use proto::nvm::AppStateRecord;
use reader_cache::store::{BookLoadStatus, LibraryScanStatus, ReaderFault, ReaderStore};

/// What the storage task needs from the firmware, beyond the card.
pub trait Host {
    /// Deliver an event the app may drop when its queue is full.
    fn send(&mut self, event: &LibraryEvent);
    /// Deliver an event that settles something the app is waiting on.
    fn send_required(&mut self, event: &LibraryEvent);
    /// Deliver the event that ends an open or announces new pages.
    fn send_loaded(&mut self, event: &LibraryEvent);
    /// The newest reader request the app has issued.
    fn latest_reader_request_id(&self) -> u32;
    /// The app-owned Type transaction, if it still owns the input/sleep gate.
    fn active_type_relayout_request_id(&self) -> Option<u32> {
        None
    }
    /// How many button presses the input task has queued so far. Image
    /// decoding reads it before it starts and gives way once it changes,
    /// so a press waits for one decode step, not a whole image.
    fn button_presses(&self) -> u32 {
        0
    }
    /// Whether the app is still waiting on the Library pick `request_id`.
    /// Read between the note painted for a pick's rescan and the scan, where
    /// the app has had its turn and nothing lets it run again before the
    /// scan ends.
    fn waiting_on_pick(&self, request_id: u32) -> bool;
    /// Put a command back on the storage queue for a later pass.
    fn requeue(&mut self, command: StorageCommand);
    /// The reader's scratch. The firmware builds it at boot, before the
    /// executor starts; a host double may build it on first use.
    fn ensure_scratch<'s>(
        &mut self,
        slot: &'s mut Option<&'static mut ReaderCacheScratch<'static>>,
    ) -> &'s mut ReaderCacheScratch<'static>;
    /// The card names a saved network.
    fn network_saved(&mut self, ssid: WifiSsid);
    /// Whether a credential write was confirmed by reading it back.
    fn wifi_storage_result(&mut self, confirmed: bool);
    /// Hand the retired scratch to the sync session, with the card's saved
    /// network and catalog listing.
    fn grant_sync_loan(
        &mut self,
        card: &mut impl Card,
        scratch: &'static mut ReaderCacheScratch<'static>,
    );
    /// Tell the sync session its loan was refused.
    fn refuse_sync_loan(&mut self);
    /// Observe the outcome of a progressive background-build slice before place
    /// resolution runs. Firmware leaves this a no-op; host tests use it to
    /// verify exact [`book_build::BackgroundStep`] transitions.
    fn note_background_build_step(&mut self, _step: book_build::BackgroundStep) {}
}

/// A pick of a book the catalog does not know yet, announced and waiting on
/// its rescan. The scan holds the card, and the bus the panel shares, for
/// about 12 s on a 1,100-book X3 card, so the caller paints the note first
/// and then runs the scan as work its loop owes, behind any frame the reader
/// asked for meanwhile. A sleep refuses the pick instead, through
/// [`StorageTask::abandon_rescan`].
///
/// The pick itself waits in [`StorageTask`], out of the caller's poll
/// frame. Touch builds carry its identity for rescan-plate publication.
#[must_use = "a pick waits on this rescan; run it with StorageTask::rescan or refuse it with abandon_rescan"]
pub struct OwedRescan {
    #[cfg(feature = "touch-ui")]
    request_id: u32,
}

#[cfg(feature = "touch-ui")]
impl OwedRescan {
    pub const fn request_id(&self) -> u32 {
        self.request_id
    }
}

/// The pick an [`OwedRescan`] stands for.
pub struct PendingRescan {
    request_id: u32,
    at: proto::library_path::BookRoot,
    locator: proto::library_path::LibraryPath,
    size: u32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadingReload {
    #[default]
    None,
    Owed {
        rebind_allowed: bool,
    },
}

/// The storage task's own state, between commands and background slices.
#[derive(Default)]
pub struct StorageTask {
    pub epub_scratch: Option<&'static mut ReaderCacheScratch<'static>>,
    pub pending_progress: Option<AppStateRecord>,
    /// True when `pending_progress` owes only `store_global_state` and must
    /// not replace the book's own place: it came from `finish_relayout_pointer`,
    /// or its page was counted in a font pack that has left its place.
    pub pending_progress_global_only: bool,
    pub pending_settings: Option<PersistedAppState>,
    pub last_progress_write: Option<Instant>,
    pub state_restored: StateRestore,
    pub background_build: Option<BackgroundBuild>,
    /// Cursor into the durable catalog for low-priority EPUB title discovery.
    metadata: Option<MetadataDiscovery>,
    /// The EPUB scratch has been handed to Wi-Fi until the next reset.
    scratch_loaned: bool,
    pub pending_place: Option<PendingPlace>,
    pub evidence_settled: Option<book_build::EvidencePlace>,
    pub pending_evidence: Option<book_build::SourceEvidenceJob>,
    pub catalog_refresh: CatalogRefresh,
    /// Set when a catalog refresh could not restore the resident reading
    /// section, so an idle slice reloads or rebuilds it once.
    reading_reload_owed: ReadingReload,
    /// The idle image work done since the reader last did anything: a
    /// command clears it, so the window around the page they moved to is
    /// looked at again (unless the store's note covers it).
    pub images: IdleImageWork,
    pending_rescan: Option<PendingRescan>,
    title_job: Option<TitleJob>,
    title_ready: Option<ReadyTitleIndex>,
    /// Consecutive failed fallback relists. The storage loop backs off the
    /// next attempt instead of requiring another user command to unblock it.
    title_fallback_refusals: u8,
    /// Failed title-index attempts in one catalog generation. Successful
    /// intermediate slices are not proof that an earlier refusal recovered.
    title_index_refusals: u8,
    title_index_retry_revision: Option<u32>,
    /// An existing on-disk index is checked once per catalog revision before
    /// discovery, but an absent/stale one is only rebuilt after that pass.
    title_index_checked_revision: Option<u32>,
    /// A finished index whose adoption hit an SD refusal still needs another
    /// readiness event, even if the reader issues no further commands.
    title_adoption_retry: bool,
    title_adoption_refusals: u8,
    frontlight: FrontlightPersist,
    /// The page a wake loaded ahead of the open that will ask for it.
    preloaded: Option<PreloadedPage>,
}

/// The book a boot handed to the app, as the app will ask to open it.
struct RestoredBook {
    index: u16,
    page: u32,
    type_settings: display::font::TypeSettings,
    portrait: bool,
}

/// A restored book's saved page, resident before the app opens the book.
#[derive(Clone, Copy)]
pub struct PreloadedPage {
    index: u16,
    catalog_epoch: u32,
    font_list: u8,
    font_pack_identity: u64,
    place: Option<book_build::SavedPlace>,
    target: book_build::PlaceTarget,
    page: u32,
}

impl PreloadedPage {
    /// Whether `command` is the open this page was loaded for, and the page
    /// is still resident. Anything else opens the book the usual way.
    fn answers(&self, command: &StorageCommand, library: &ReaderStore) -> bool {
        let StorageCommand::OpenBook {
            book_id,
            index,
            type_settings,
            portrait,
            previous: None,
            pointer: None,
            catalog_epoch,
            resolve_place: true,
            ..
        } = *command
        else {
            return false;
        };
        let pack_identity = if type_settings.family == display::font::FontFamily::Custom {
            library.font_pack_identity(type_settings.pack)
        } else {
            0
        };
        index == self.index
            && self.catalog_epoch == library.catalog_epoch()
            && self.font_list == library.font_list()
            && self.font_pack_identity == pack_identity
            && catalog_epoch.is_none_or(|named| named == self.catalog_epoch)
            && type_settings == library.type_settings()
            && portrait == library.portrait()
            && library.loaded_reader_row(book_id) == Some(usize::from(index))
            && library.covers_global_page(usize::from(index), self.page)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FrontlightPersist {
    saved: Option<(u8, u8)>,
    pending: Option<proto::nvm::FrontlightRecord>,
}

impl FrontlightPersist {
    fn sync_values(&mut self, card: &mut impl Card, brightness: u8, warmth: u8, explicit: bool) {
        let wanted = (brightness.min(100), warmth.min(100));
        let needs_write = self.pending.is_some()
            || self
                .saved
                .map(|prev| prev != wanted)
                .unwrap_or(explicit || wanted != (0, 0));
        if !needs_write {
            return;
        }
        let record = proto::nvm::FrontlightRecord {
            brightness: wanted.0,
            warmth: wanted.1,
        };
        if book_build::store_frontlight(card, record) {
            self.saved = Some(wanted);
            self.pending = None;
        } else {
            self.pending = Some(record);
        }
    }

    fn flush(&mut self, card: &mut impl Card) -> bool {
        let Some(record) = self.pending else {
            return true;
        };
        if book_build::store_frontlight(card, record) {
            self.saved = Some((record.brightness, record.warmth));
            self.pending = None;
            true
        } else {
            false
        }
    }
}

fn restore_or_flush_frontlight(
    card: &mut impl Card,
    host: &mut impl Host,
    frontlight: &mut FrontlightPersist,
) {
    if frontlight.pending.is_some() {
        let _ = frontlight.flush(card);
    } else if frontlight.saved.is_none() {
        if let Some(light) = book_build::load_frontlight(card) {
            frontlight.saved = Some((light.brightness, light.warmth));
            host.send_required(&LibraryEvent::FrontlightRestored {
                brightness: light.brightness,
                warmth: light.warmth,
            });
        }
    }
}

struct TitleJob {
    revision: u32,
    validation_only: bool,
    job: reader_cache::title_index_disk::IndexJob,
}

struct ReadyTitleIndex {
    revision: u32,
    snapshot: reader_cache::title_index_disk::Snapshot,
}

/// A catalog refresh that waited on a refused position write. A background
/// slice requeues it after the slice's backoff, so a card that keeps refusing
/// is retried on a timer rather than straight away. Once the retry gets past
/// the write it is an ordinary refresh: a scan that then fails is not retried,
/// as no refresh's is. Any other scan that lands settles it first.
#[derive(Clone, Copy, Debug, Default)]
pub struct CatalogRefresh {
    pub owed: bool,
    pub refusals: u8,
}

impl CatalogRefresh {
    /// Owe the refresh again, after one more refused write.
    fn refuse(&mut self) {
        self.owed = true;
        self.refusals = self.refusals.saturating_add(1);
    }
}

impl StorageTask {
    fn metadata_due(&self, library: &ReaderStore) -> bool {
        !self.scratch_loaned
            && matches!(library.status, LibraryScanStatus::Ready)
            && library.catalog_count() > 0
            && self.metadata.as_ref().is_none_or(|job| {
                job.epoch != library.catalog_epoch() || job.next_row < library.catalog_count()
            })
    }

    fn retry_title_adoption(&mut self, ready: ReadyTitleIndex) {
        self.title_ready = Some(ready);
        self.title_adoption_retry = true;
        self.title_adoption_refusals = self.title_adoption_refusals.saturating_add(1).min(8);
    }

    fn announce_title_index(&mut self, host: &mut impl Host, library: &ReaderStore) {
        if self
            .title_ready
            .as_ref()
            .is_some_and(|ready| ready.revision != library.title_index_revision())
        {
            self.title_ready = None;
            self.title_adoption_retry = false;
            self.title_adoption_refusals = 0;
        }
        if self.title_ready.is_some() {
            self.title_adoption_retry = false;
            host.send_required(&LibraryEvent::TitleIndexReady {
                browse_epoch: library.browse_epoch(),
            });
        }
    }

    #[expect(clippy::too_many_arguments)] // Card, host, store, orientation, request identity, and optional selection.
    fn adopt_title_index(
        &mut self,
        card: &mut impl Card,
        host: &mut impl Host,
        library: &mut ReaderStore,
        portrait: bool,
        request_id: u32,
        browse_epoch: u32,
        selection: Option<u16>,
    ) {
        if !host.waiting_on_pick(request_id) {
            host.send_required(&LibraryEvent::RowFailed { request_id });
            self.announce_title_index(host, library);
            return;
        }
        let Some(ready) = self.title_ready.take() else {
            host.send_required(&LibraryEvent::RowFailed { request_id });
            return;
        };
        if ready.revision != library.title_index_revision()
            || browse_epoch != library.browse_epoch()
        {
            if ready.revision == library.title_index_revision() {
                self.title_ready = Some(ready);
            }
            host.send_required(&LibraryEvent::RowFailed { request_id });
            self.announce_title_index(host, library);
            return;
        }
        let selection = selection.unwrap_or_else(|| library.browse().selection());
        crate::library_sd::ensure_folder_page(card, library, selection, portrait);
        let landing = stale_landing_at(library, selection);
        if matches!(landing, StaleLanding::Cursor) && library.browse().count() != 0 {
            // A transient page read refusal must not discard a finished build.
            self.retry_title_adoption(ready);
            host.send_required(&LibraryEvent::RowFailed { request_id });
            return;
        }
        let hint = match &landing {
            StaleLanding::Book(at, locator, size) => {
                match crate::library_sd::find_index_by_locator(card, *at, locator.as_str(), *size) {
                    crate::library_sd::CatalogRow::Found(row) => Some(row),
                    _ => None,
                }
            }
            _ => None,
        };
        let checkpoint = library.browse_checkpoint();
        let prior_browse_epoch = library.browse_epoch();
        let previous_snapshot = library.title_index_snapshot();
        let previous_overlays = library.title_overlays().clone();
        library.set_title_index_snapshot(ready.snapshot.into_bytes());
        let listed = card
            .with_root(|root| match &landing {
                StaleLanding::Book(at, locator, size) => match hint {
                    Some(row) => reader_cache::browse::relist_on_book_indexed(
                        library, root, portrait, *at, locator, *size, row,
                    ),
                    None => reader_cache::browse::relist_on_book_sized(
                        library, root, portrait, *at, locator, *size,
                    ),
                },
                StaleLanding::Folder(name) => {
                    reader_cache::browse::relist_on_folder(library, root, portrait, name.as_str())
                }
                StaleLanding::Cursor => reader_cache::browse::list_here(library, root, portrait),
            })
            .ok()
            .flatten();
        if let Some(listing) = listed {
            self.title_adoption_retry = false;
            self.title_adoption_refusals = 0;
            library.retire_browse_addresses_after_relist();
            host.send_required(&LibraryEvent::FolderListed {
                // The index now owns the rows even if the reader backed out
                // of the wait; a newer browse generation must be adopted.
                request_id: None,
                browse_epoch: library.browse_epoch(),
                depth: listing.depth,
                count: listing.count,
                books: listing.books,
                selection: listing.selection,
            });
            request_stale_catalog_refresh(host, library);
        } else {
            if ready.revision == library.title_index_revision() {
                // The relist failed without invalidating its proof. Restore
                // the prior view and retain the finished index for retry.
                library.restore_title_index_after_failed_adoption(
                    previous_snapshot,
                    previous_overlays,
                );
                self.retry_title_adoption(ready);
            }
            // Index validation inside the relist can retire the browse epoch
            // before a later page read fails. RowFailed carries no epoch, so
            // fence the restored folder until an unsolicited background
            // relist can synchronize the app's selection and generation.
            library.restore_browse_after_failed_move(checkpoint, prior_browse_epoch);
            host.send_required(&LibraryEvent::RowFailed { request_id });
        }
    }

    /// Run `check`, then the boot's catalog load, in one card session. When
    /// `check` answers false the load never runs and this returns false. A
    /// card that will not open skips the check.
    ///
    /// `into_reading` says the app opens the restored book at once, so a
    /// complete cache gives up its page here too.
    #[inline(never)]
    #[expect(clippy::too_many_arguments)] // Card, host, store, fonts, orientation, reading wake, and the check.
    #[must_use = "the check may have asked for a reset"]
    pub fn boot<C: Card>(
        &mut self,
        card: &mut C,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
        font_metrics: &mut crate::custom_font::MetricCache,
        portrait: bool,
        into_reading: bool,
        check: &mut impl BootCheck<C>,
    ) -> bool {
        let Self {
            pending_settings,
            state_restored,
            pending_place,
            background_build,
            frontlight,
            preloaded,
            ..
        } = self;
        #[cfg(not(feature = "touch-ui"))]
        let _ = (pending_place, background_build);
        #[cfg(feature = "touch-ui")]
        let epoch_before = sd_library.catalog_epoch();
        let went_on = in_one_session_after(card, check, |card| {
            load_network_and_font(
                card,
                host,
                sd_library,
                font_metrics,
                pending_settings,
                #[cfg(feature = "touch-ui")]
                pending_place,
            );
            restore_or_flush_frontlight(card, host, frontlight);
            let restored = load_catalog_and_restore(
                card,
                host,
                sd_library,
                state_restored,
                #[cfg(feature = "touch-ui")]
                epoch_before,
                #[cfg(feature = "touch-ui")]
                pending_place,
                #[cfg(feature = "touch-ui")]
                background_build,
                portrait,
            );
            // Last, so nothing after it can take the text arena back.
            if let Some(book) = restored.filter(|_| into_reading) {
                *preloaded = preload_page(card, sd_library, font_metrics, &book);
            }
        })
        .is_some();
        if went_on {
            self.announce_title_index(host, sd_library);
        }
        went_on
    }

    /// Run one storage command.
    ///
    /// Every entry point here is out of line, so the arms' multi-KB scratch
    /// stays out of the task loop's poll frame.
    ///
    /// A pick that needs a rescan comes back unfinished, so the caller can
    /// paint before the scan holds the card. Pass it to [`Self::rescan`], or
    /// to [`Self::abandon_rescan`] when the panel is about to sleep. Finish or
    /// abandon that pick before handling another storage command.
    #[inline(never)]
    #[expect(clippy::too_many_arguments)] // Incoming command plus the storage task's full borrow set.
    #[must_use = "a pick waits on this rescan; run it with StorageTask::rescan or refuse it with abandon_rescan"]
    pub fn handle(
        &mut self,
        command: StorageCommand,
        card: &mut impl Card,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
        font_metrics: &mut crate::custom_font::MetricCache,
        sync_session: &mut SyncSession,
        portrait: bool,
    ) -> Option<OwedRescan> {
        self.title_fallback_refusals = 0;
        if let StorageCommand::AdoptTitleIndex {
            request_id,
            browse_epoch,
            selection,
        } = command
        {
            if sync_session.admits(&command) {
                self.adopt_title_index(
                    card,
                    host,
                    sd_library,
                    portrait,
                    request_id,
                    browse_epoch,
                    selection,
                );
            } else {
                host.send_required(&LibraryEvent::RowFailed { request_id });
            }
            return None;
        }
        // The reader is back, and may be on another page.
        self.images = IdleImageWork::default();
        handle_storage_command(
            command,
            card,
            host,
            sd_library,
            font_metrics,
            &mut self.epub_scratch,
            sync_session,
            &mut self.pending_progress,
            &mut self.pending_progress_global_only,
            &mut self.pending_settings,
            &mut self.last_progress_write,
            &mut self.state_restored,
            &mut self.background_build,
            &mut self.pending_place,
            &mut self.catalog_refresh,
            &mut self.reading_reload_owed,
            portrait,
            &mut self.pending_rescan,
            &mut self.frontlight,
            &mut self.preloaded,
        );
        self.scratch_loaned = sync_session.active();
        self.announce_title_index(host, sd_library);
        self.pending_rescan.as_ref().map(|pending| {
            #[cfg(not(feature = "touch-ui"))]
            let _ = pending;
            OwedRescan {
                #[cfg(feature = "touch-ui")]
                request_id: pending.request_id,
            }
        })
    }

    /// Finish a pick that [`Self::handle`] left owing a rescan: attempt the
    /// scan, then answer the pick from the available catalog.
    ///
    /// Sends `RowFailed` without scanning if the app no longer waits on the
    /// pick, by [`Host::waiting_on_pick`], or pending progress cannot be saved.
    /// After a scan attempt, sends `Scanned` even if the old catalog was retained.
    /// A missing or unreadable row sends `RowFailed` and relists the root; a found
    /// row sends `RowIsBook` and relists the current folder. `portrait` selects
    /// the listing's layout.
    #[inline(never)]
    pub fn rescan(
        &mut self,
        _owed: OwedRescan,
        card: &mut impl Card,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
        #[cfg_attr(not(feature = "touch-ui"), allow(unused_variables))]
        font_metrics: &mut crate::custom_font::MetricCache,
        portrait: bool,
    ) {
        let Some(PendingRescan {
            request_id,
            at,
            locator,
            size,
        }) = self.pending_rescan.take()
        else {
            return;
        };
        // The note's refresh let the app run, and Back is the one press it
        // takes while a pick waits. A pick walked away from gets no scan: the
        // app may since have asked for its own book by the row it holds in
        // this catalog, and a scan would renumber that row under it. Answered
        // anyway, so a wait this host misjudged still ends.
        if !host.waiting_on_pick(request_id) {
            slog!(
                "sd: pick request={} walked away from before its rescan",
                request_id
            );
            host.send_required(&LibraryEvent::RowFailed { request_id });
            return;
        }
        #[cfg(feature = "touch-ui")]
        let epoch_before = sd_library.catalog_epoch();
        let Some(scan) = scan_books_after_flush(
            card,
            sd_library,
            &mut self.pending_progress,
            &mut self.pending_progress_global_only,
            &mut self.last_progress_write,
            &mut self.pending_place,
            &mut self.catalog_refresh,
        ) else {
            // Nothing moved, and the page is still resident for the next
            // pick to write.
            host.send_required(&LibraryEvent::RowFailed { request_id });
            return;
        };
        restore_saved_state(card, host, sd_library, &mut self.state_restored, true);
        host.send(&LibraryEvent::Scanned {
            count: sd_library.catalog_count_u16(),
            catalog_epoch: sd_library.catalog_epoch(),
        });
        scan.send_retired_wait(host);
        #[cfg(feature = "touch-ui")]
        retire_relayout_after_scan(
            card,
            host,
            sd_library,
            font_metrics,
            epoch_before,
            &mut self.pending_place,
            &mut self.background_build,
            &mut self.epub_scratch,
        );
        // A failed scan may leave the old catalog in place. It cannot prove
        // that the physical row which prompted this scan still exists.
        if crate::library_sd::live_book(card, at, &locator, size)
            != crate::library_sd::LiveBook::Present
        {
            relist_library_folder(card, host, sd_library, portrait);
            host.send_required(&LibraryEvent::RowFailed { request_id });
            return;
        }
        // Find the picked book by its place in the new catalog. The answer
        // carries `Scanned`'s epoch, so it goes after.
        match crate::library_sd::find_index_by_locator(card, at, locator.as_str(), size) {
            crate::library_sd::CatalogRow::Found(index) => {
                host.send_required(&LibraryEvent::RowIsBook {
                    request_id,
                    index,
                    catalog_epoch: sd_library.catalog_epoch(),
                });
                // The scan changed only the catalog, so browsing stays in
                // this folder, on the book picked. Relist it after the answer
                // to replace the catalog total `Scanned` showed.
                sd_library.retire_browse_addresses();
                relist_library_folder_here(
                    card,
                    host,
                    sd_library,
                    portrait,
                    (at, &locator, size, index),
                );
            }
            // Still not in the catalog, or the card would not answer: back to
            // the root, as after any rescan.
            crate::library_sd::CatalogRow::Rebuild | crate::library_sd::CatalogRow::Unreadable => {
                relist_library_folder(card, host, sd_library, portrait);
                host.send_required(&LibraryEvent::RowFailed { request_id });
            }
        }
    }

    /// Refuse the pick [`Self::handle`] left owing a rescan, without scanning.
    ///
    /// For a sleep, which is terminal: a 12 s scan now would only hold the
    /// note on the panel ahead of the sleep image. The refusal is required,
    /// so a sleep a late press abandons finds the Library with nothing
    /// waiting. The catalog is untouched, and `handle` already wrote the
    /// position.
    #[inline(never)]
    pub fn abandon_rescan(&mut self, _owed: OwedRescan, host: &mut impl Host) {
        if let Some(PendingRescan { request_id, .. }) = self.pending_rescan.take() {
            slog!("sd: sleeping instead of rescanning for a pick; refusing it");
            host.send_required(&LibraryEvent::RowFailed { request_id });
        }
    }

    /// Put a coalesced position on the card, as a sleep or a loan must first.
    #[inline(never)]
    pub fn flush_pending_progress(
        &mut self,
        card: &mut impl Card,
        sd_library: &mut ReaderStore,
    ) -> bool {
        let progress_ok = flush_pending_progress_with_mode(
            card,
            sd_library,
            &mut self.pending_progress,
            &mut self.pending_progress_global_only,
            &mut self.last_progress_write,
            &mut self.pending_place,
        );
        // Settings-only persistence remains best-effort. On touch boards a
        // finalized light edit is owed data, like reading progress: refuse
        // this sleep attempt on write failure and retain it for the next
        // flush. With no pending light write, flush succeeds even without a
        // card. C3 retains its existing best-effort light policy.
        let _ = flush_pending_settings(card, sd_library, &mut self.pending_settings);
        let light_ok = self.frontlight.flush(card);
        #[cfg(feature = "touch-ui")]
        {
            progress_ok && light_ok
        }
        #[cfg(not(feature = "touch-ui"))]
        {
            let _ = light_ok;
            progress_ok
        }
    }

    /// Whether this task owes itself a background slice: a walk, a waiting
    /// place, images of the open book to decode, or reading the open book's
    /// bytes. `last_request` is the last render, which says which page of
    /// which book the reader is on.
    pub fn background_owed(
        &self,
        sd_library: &ReaderStore,
        last_request: Option<RenderRequest>,
    ) -> bool {
        self.catalog_refresh.owed
            || (sd_library.title_fallback_pending()
                && last_request.is_some_and(|request| request.view == AppView::Library))
            || self.title_job.is_some()
            || self.title_adoption_retry
            || self
                .title_ready
                .as_ref()
                .is_some_and(|ready| ready.revision != sd_library.title_index_revision())
            || (sd_library.title_index_requested() && self.title_ready.is_none())
            || self.background_build.is_some()
            || self.place_rebind_owed()
            || self.reading_reload_step(sd_library, last_request).is_some()
            || self.image_step(sd_library, last_request).is_some()
            || self
                .pending_place
                .as_ref()
                .is_some_and(|waiting| pending_place_due(waiting, last_request))
            || self.pending_evidence.is_some()
            || self.metadata_due(sd_library)
            || book_build::evidence_place(sd_library)
                .is_some_and(|place| self.evidence_settled.as_ref() != Some(&place))
    }

    /// The image work the next slice does for the page on screen, while
    /// that page's book is the loaded one, laid out and resident, and has
    /// images not known to be settled: the window around the page first,
    /// then, with no walk left, the rest of the book.
    fn image_step(
        &self,
        sd_library: &ReaderStore,
        last_request: Option<RenderRequest>,
    ) -> Option<(usize, u32, IdleImageStep)> {
        let request = last_request.filter(|request| request.view == AppView::Reading)?;
        #[cfg(feature = "touch-ui")]
        if self
            .pending_place
            .as_ref()
            .is_some_and(|waiting| waiting.canceled_relayout)
        {
            return None;
        }
        let index = sd_library.loaded_reader_row(request.book_id)?;
        if request.image_mode != app_core::ImageMode::Display
            || sd_library.reader_status() != BookLoadStatus::Ready
            || sd_library.portrait() != app_core::is_portrait(request.orientation)
            || sd_library.type_settings() != request.type_settings()
            || !sd_library.page_exists(request.page)
        {
            return None;
        }
        let layout_pending = self
            .background_build
            .is_some_and(|pending| pending.book_id == request.book_id);
        let step = self.images.next(sd_library, request.page, layout_pending);
        // The cover waits for a place the reader is waiting on.
        let place_due = self
            .pending_place
            .as_ref()
            .is_some_and(|waiting| pending_place_due(waiting, last_request));
        if step == IdleImageStep::Nothing || (step == IdleImageStep::Cover && place_due) {
            return None;
        }
        Some((index, request.page, step))
    }

    /// One idle image pass, in a slice of its own. A window pass that
    /// decoded an image the page on screen shows announces the page again,
    /// so the picture replaces its placeholder.
    #[inline(never)]
    #[expect(clippy::too_many_arguments)] // Card, host, store, target book/page, and incremental image step.
    fn image_slice(
        &mut self,
        card: &mut impl Card,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
        book_id: u32,
        index: usize,
        page: u32,
        step: IdleImageStep,
    ) {
        let scratch = host.ensure_scratch(&mut self.epub_scratch);
        let presses = host.button_presses();
        let gives_way = || host.button_presses() != presses;
        let pass = match step {
            IdleImageStep::Window => ImagePass::Window,
            IdleImageStep::Rest => ImagePass::Rest,
            IdleImageStep::Cover => {
                let made = image_session::make_cover_while_idle(
                    card, sd_library, index, scratch, &gives_way,
                );
                // After a card fault or a book it could not reach, the cover
                // pass waits for the reader's next action. A pass a press
                // stopped runs again by itself.
                if !matches!(made, Some(outcome) if outcome.settled())
                    && made != Some(CoverOutcome::Cancelled)
                {
                    self.images.cover_stuck = true;
                }
                return;
            }
            IdleImageStep::Nothing => return,
        };
        let end = image_session::decode_images_while_idle(
            card, sd_library, index, page, scratch, pass, &gives_way,
        );
        match pass {
            ImagePass::Window => {
                if end.finished {
                    self.images.window_tried = true;
                }
            }
            // Through without settling the book and without decoding: a
            // card fault. Not again until the reader does something.
            ImagePass::Rest => {
                if end.finished && !end.worked && !sd_library.book_images_settled() {
                    self.images.rest_stuck = true;
                }
            }
        }
        if end.screen_decoded {
            host.send_loaded(&LibraryEvent::Loaded {
                book_id,
                pages: sd_library.advertised_page_count(),
                complete: !sd_library.book_index_is_partial(),
                chapters: sd_library.chapter_count_for_ui(),
                current_chapter: sd_library.current_chapter(),
                chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
                chapter_subsections: reader_cache::store::chapter_subsections_for_event(sd_library),
                position: None,
                // The page's pixels changed under the reader: a picture
                // where its placeholder was.
                text_replaced: true,
                request_tag: 0,
                layout_stamp: Some(app_core::LayoutStamp::for_settings(
                    sd_library.type_settings(),
                    sd_library.portrait(),
                )),
                #[cfg(feature = "touch-ui")]
                place_pending: pending_place_active(&self.pending_place, book_id),
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
            });
        }
    }

    fn place_rebind_owed(&self) -> bool {
        self.pending_place
            .as_ref()
            .is_some_and(|waiting| waiting.rebind_owed && !waiting.stopped)
    }

    /// Retry the rebind a refused post-scan lookup deferred. `true` when this
    /// slice is spent (either the card refused again, or a resolved rebind
    /// yields so an owed reading reload runs before the old walk). After
    /// `PLACE_READ_REFUSALS` refusals the book is reported unreadable, as the
    /// reading reload does, and the hold stays.
    fn place_rebind_slice(
        &mut self,
        card: &mut impl Card,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
    ) -> bool {
        if !self.place_rebind_owed() {
            return false;
        }
        let Some(waiting) = self.pending_place.as_mut() else {
            return false;
        };
        let book_id = waiting.hold.book_id();
        let held_owner = sd_library.loaded_book_identity(book_id) == Some(waiting.source_identity);
        let Some(handle) = ReaderStore::selected_book_index(book_id).filter(|_| held_owner) else {
            // Another book is loaded now, and the place slice's own row check
            // settles this wait.
            waiting.rebind_owed = false;
            return false;
        };
        let lookup = crate::library_sd::load_reader_entry_checked(card, sd_library, handle);
        if lookup != Err(ReaderFault::Card) {
            if let ReadingReload::Owed { rebind_allowed } = &mut self.reading_reload_owed {
                *rebind_allowed = false;
            }
            if let Some(event) =
                rebind_place_after_scan(sd_library, &mut self.pending_place, handle, true, lookup)
            {
                host.send_required(&event);
            }
            return lookup.is_ok() && self.reading_reload_owed != ReadingReload::None;
        }
        let Some(waiting) = self.pending_place.as_mut() else {
            return true;
        };
        waiting.refusals = waiting.refusals.saturating_add(1);
        if waiting.refusals < PLACE_READ_REFUSALS {
            return true;
        }
        slog!("restore: the card kept refusing the place's rebind");
        waiting.rebind_owed = false;
        waiting.stopped = true;
        waiting.paused_away = false;
        sd_library.reader_resolution_failed(handle);
        sd_library.set_reader_fault(ReaderFault::Card);
        self.background_build = None;
        self.reading_reload_owed = ReadingReload::None;
        host.send_required(&LibraryEvent::BookOpenUnreadable {
            book_id,
            request_tag: 0,
        });
        true
    }

    /// Whether an active Reading frame's arena was left empty while the book
    /// stays marked `Ready` (for instance after a scan whose section restore
    /// could not hit the card), so an idle slice should reload or rebuild it.
    fn reading_reload_step(
        &self,
        sd_library: &ReaderStore,
        last_request: Option<RenderRequest>,
    ) -> Option<(u32, usize, u16, u32)> {
        let ReadingReload::Owed { rebind_allowed } = self.reading_reload_owed else {
            return None;
        };
        if self.place_rebind_owed() {
            return None;
        }
        let request = last_request.filter(|request| request.view == AppView::Reading)?;
        let handle = ReaderStore::selected_book_index(request.book_id)?;
        #[cfg(feature = "touch-ui")]
        if self.pending_place.as_ref().is_some_and(|waiting| {
            waiting.canceled_relayout || (!waiting.stopped && waiting.relayout_request_id.is_some())
        }) {
            return None;
        }
        // Only reload books verified on a live catalog row (or whose active
        // handle hit a transient card refusal during post-scan rebind); deleted
        // books are left to explicit reader actions so an idle slice does not
        // mark them unreadable and close an open overlay.
        if sd_library.text_holds_toc()
            || sd_library.reader_status() != BookLoadStatus::Ready
            || sd_library.page_count() > 0
            || sd_library.portrait() != app_core::is_portrait(request.orientation)
            || sd_library.type_settings() != request.type_settings()
            || (sd_library.loaded_reader_row(request.book_id).is_none()
                && !(rebind_allowed && sd_library.reader_handle() == Some(handle)))
        {
            return None;
        }
        Some((request.book_id, handle, request.chapter, request.page))
    }

    #[inline(never)]
    #[expect(clippy::too_many_arguments)] // Card, host, store, font metrics, book identity, handle, and target page.
    fn reading_reload_slice(
        &mut self,
        card: &mut impl Card,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
        font_metrics: &mut crate::custom_font::MetricCache,
        book_id: u32,
        handle: usize,
        chapter: u16,
        page: u32,
    ) {
        self.reading_reload_owed = ReadingReload::None;
        let row = match crate::library_sd::load_reader_entry_checked(card, sd_library, handle) {
            Ok(row) => row,
            Err(fault) => {
                sd_library.reader_resolution_failed(handle);
                sd_library.set_reader_fault(fault);
                self.background_build = None;
                if let Some(waiting) = self.pending_place.as_mut() {
                    if waiting.hold.book_id() == book_id {
                        waiting.stopped = true;
                        waiting.paused_away = false;
                    }
                }
                host.send_required(&LibraryEvent::BookOpenUnreadable {
                    book_id,
                    request_tag: 0,
                });
                return;
            }
        };
        let scratch = host.ensure_scratch(&mut self.epub_scratch);
        let outcome = book_build::build_or_load_book_cache(
            card,
            sd_library,
            row,
            chapter,
            page as usize,
            scratch,
            font_metrics,
        );
        apply_build_outcome(&mut self.background_build, outcome, book_id);
        let mut landed_position = None;
        let requested_readable = sd_library.reader_status() == BookLoadStatus::Ready
            && sd_library.page_count() > 0
            && sd_library.holds_global_page(page);
        if !requested_readable {
            let pages = sd_library.advertised_page_count();
            let first_fallback = if page >= pages && pages > 0 {
                pages - 1
            } else {
                0
            };
            for candidate in [first_fallback, 0] {
                if candidate == page {
                    continue;
                }
                if load_target_page(
                    card,
                    host,
                    sd_library,
                    row as u16,
                    candidate,
                    book_id,
                    &mut self.epub_scratch,
                    font_metrics,
                    &mut self.background_build,
                ) {
                    landed_position = Some(candidate);
                    break;
                }
                if candidate == 0 {
                    break;
                }
            }
        }
        let target_page = landed_position.unwrap_or(page);
        if sd_library.reader_status() == BookLoadStatus::Ready
            && sd_library.page_count() > 0
            && sd_library.holds_global_page(target_page)
        {
            rebind_pending_place_row(sd_library, &mut self.pending_place, book_id, row);
            if let Some(fallback) = landed_position {
                let id = source_identity(sd_library, book_id);
                let updated = match self.pending_place.as_mut() {
                    Some(waiting)
                        if waiting.hold.book_id() == book_id && waiting.source_identity == id =>
                    {
                        // The reload's fallback is not a reader choice; keep both
                        // the old landing and the fallback protected against saves
                        // and leave any unfinished restore live for later slices.
                        let moved = waiting.hold.landed() != fallback;
                        waiting.hold.settled_on(fallback);
                        waiting.paused_away = false;
                        waiting.resolved_page = None;
                        if moved {
                            waiting.awaiting_landing = true;
                        }
                        true
                    }
                    _ => false,
                };
                if !updated {
                    // The reload fell back without an existing hold; guard the
                    // unchosen fallback so autosave or sleep cannot overwrite
                    // the durable reading place until the reader navigates away.
                    self.pending_place = Some(PendingPlace {
                        hold: {
                            let mut hold = app_core::storage_loop::PlaceHold::new(book_id, page);
                            hold.settled_on(fallback);
                            hold
                        },
                        index: row as u16,
                        source_identity: id,
                        place: book_build::SavedPlace::Place {
                            anchor: proto::anchor::ContentAnchor::at(0, 0),
                            exact: false,
                            progression: None,
                        },
                        refusals: 0,
                        stopped: true,
                        paused_away: false,
                        chosen: false,
                        awaiting_landing: false,
                        fallback_hold: true,
                        relayout_request_id: None,
                        resolved_page: None,
                        rebind_owed: false,
                        #[cfg(feature = "touch-ui")]
                        canceled_relayout: false,
                        #[cfg(feature = "touch-ui")]
                        deferred_pointer: None,
                        #[cfg(feature = "touch-ui")]
                        rollback_layout: None,
                    });
                }
            }
            host.send_loaded(&LibraryEvent::Loaded {
                book_id,
                pages: sd_library.advertised_page_count(),
                complete: !sd_library.book_index_is_partial(),
                chapters: sd_library.chapter_count_for_ui(),
                current_chapter: sd_library.current_chapter(),
                chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
                chapter_subsections: reader_cache::store::chapter_subsections_for_event(sd_library),
                position: landed_position,
                text_replaced: true,
                request_tag: 0,
                layout_stamp: Some(app_core::LayoutStamp::for_settings(
                    sd_library.type_settings(),
                    sd_library.portrait(),
                )),
                #[cfg(feature = "touch-ui")]
                place_pending: pending_place_active(&self.pending_place, book_id),
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
            });
        } else {
            if sd_library.reader_status() == BookLoadStatus::Ready {
                sd_library.set_reader_status(BookLoadStatus::Error);
            }
            self.background_build = None;
            if let Some(waiting) = self.pending_place.as_mut() {
                if waiting.hold.book_id() == book_id {
                    waiting.stopped = true;
                    waiting.paused_away = false;
                }
            }
            host.send_required(&LibraryEvent::BookOpenUnreadable {
                book_id,
                request_tag: 0,
            });
        }
    }

    /// How far `book_id`'s background build has got, for the reading footer:
    /// the walk's own count, so it lives and dies with the walk.
    pub fn build_progress(&self, book_id: u32) -> Option<proto::progress::JobProgress> {
        self.background_build
            .filter(|pending| pending.book_id == book_id)
            .and(self.epub_scratch.as_deref())
            .and_then(ReaderCacheScratch::build_progress)
    }

    /// Whether the next slice can advance the cooperative title-index job.
    /// This is shared with the scheduler so an ineligible index retry never
    /// slows a book build or image pass that can run instead.
    fn title_index_step_eligible(
        &self,
        sd_library: &ReaderStore,
        last_request: Option<RenderRequest>,
    ) -> bool {
        sd_library.title_index_requested()
            && (!self.metadata_due(sd_library)
                || self
                    .title_job
                    .as_ref()
                    .is_some_and(|job| job.validation_only)
                || (self.title_job.is_none()
                    && sd_library.title_index_snapshot().is_none()
                    && self.title_index_checked_revision
                        != Some(sd_library.title_index_revision())))
            && self.title_ready.is_none()
            && (self.background_build.is_none()
                || last_request.is_some_and(|request| request.view == AppView::Library))
            && self
                .pending_place
                .as_ref()
                .is_none_or(|place| !pending_place_due(place, last_request))
            && self.image_step(sd_library, last_request).is_none()
    }

    /// A gated Type relayout may need sliced storage work to resolve its
    /// saved anchor. Other background work remains subject to the touch veto.
    pub fn type_relayout_place_pending(&self, request_id: Option<u32>) -> bool {
        request_id.is_some()
            && self.pending_place.as_ref().is_some_and(|waiting| {
                !waiting.stopped && waiting.relayout_request_id == request_id
            })
    }

    fn image_step_eligible(
        &self,
        sd_library: &ReaderStore,
        last_request: Option<RenderRequest>,
        active_relayout: Option<u32>,
    ) -> Option<(usize, u32, IdleImageStep)> {
        if self.type_relayout_place_pending(active_relayout) {
            return None;
        }
        self.image_step(sd_library, last_request)
    }

    /// Backoff for the *next eligible* background operation, in the same
    /// priority order as background_step. Never let failures belonging to a
    /// suspended task delay another task's successful slices.
    pub fn background_attempts(
        &self,
        sd_library: &ReaderStore,
        last_request: Option<RenderRequest>,
    ) -> u8 {
        self.background_attempts_for(sd_library, last_request, None)
    }

    /// Backoff for the *next eligible* background operation, respecting an
    /// active Type relayout's suppression of background image decodes.
    pub fn background_attempts_for(
        &self,
        sd_library: &ReaderStore,
        last_request: Option<RenderRequest>,
        active_relayout: Option<u32>,
    ) -> u8 {
        if sd_library.title_fallback_pending()
            && last_request.is_some_and(|request| request.view == AppView::Library)
        {
            return self.title_fallback_refusals;
        }
        if self.catalog_refresh.owed {
            return self.catalog_refresh.refusals;
        }
        if self.title_adoption_retry {
            return self.title_adoption_refusals;
        }
        if self.reading_reload_step(sd_library, last_request).is_some() {
            return 0;
        }
        if self.title_index_step_eligible(sd_library, last_request) {
            return if self.title_job.is_none()
                && self.title_index_retry_revision == Some(sd_library.title_index_revision())
            {
                self.title_index_refusals
            } else {
                0
            };
        }
        if self.place_rebind_owed() {
            return self
                .pending_place
                .as_ref()
                .map_or(0, |waiting| waiting.refusals);
        }
        if self
            .image_step_eligible(sd_library, last_request, active_relayout)
            .is_some()
        {
            return 0;
        }
        if let Some(pending) = self.background_build {
            return pending.attempts;
        }
        if let Some(waiting) = self
            .pending_place
            .as_ref()
            .filter(|waiting| pending_place_due(waiting, last_request))
        {
            return waiting.refusals;
        }
        // Source evidence outranks metadata discovery. Its work may not be
        // armed until background_step, so account for both the active job and
        // an unsettled place before consulting metadata retry backoff.
        if self.pending_evidence.is_some()
            || book_build::evidence_place(sd_library)
                .is_some_and(|place| self.evidence_settled.as_ref() != Some(&place))
        {
            return 0;
        }
        if self.metadata_due(sd_library) {
            return self
                .metadata
                .as_ref()
                .map_or(0, |job| job.failed_reads.max(job.catalog_failed_reads));
        }
        0
    }

    /// Run one background slice. `last_request` is the last render, which
    /// says which page of which book the reader is on.
    #[inline(never)]
    pub fn background_step(
        &mut self,
        card: &mut impl Card,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
        font_metrics: &mut crate::custom_font::MetricCache,
        last_request: Option<RenderRequest>,
    ) {
        if sd_library.title_fallback_pending()
            && last_request.is_some_and(|request| request.view == AppView::Library)
        {
            // A render discovered corruption without access to the app
            // event channel. Repair in storage, and publish the new cursor
            // before any filename-order row can be selected.
            let checkpoint = sd_library.browse_checkpoint();
            let anchor = sd_library.title_fallback_anchor().cloned();
            sd_library.set_title_fallback_pending(false);
            let portrait =
                last_request.is_some_and(|request| app_core::is_portrait(request.orientation));
            sd_library.browse_mut().start_at_top();
            let listed = card
                .with_root(|root| {
                    match reader_cache::browse::relist_for_fallback(
                        sd_library,
                        root,
                        portrait,
                        anchor.as_ref(),
                    ) {
                        reader_cache::browse::AnchorRelist::Listed(listing) => Some(listing),
                        reader_cache::browse::AnchorRelist::Unreadable => {
                            // An SD refusal proves nothing about the physical
                            // folder or row. Preserve both for a later retry.
                            None
                        }
                        reader_cache::browse::AnchorRelist::Missing => {
                            // Only a completed walk proving the selected
                            // child absent can abandon that physical anchor.
                            sd_library.browse_mut().start_at_top();
                            reader_cache::browse::list_here(sd_library, root, portrait)
                        }
                        reader_cache::browse::AnchorRelist::MissingFolder => {
                            // A completed path resolution proved this folder
                            // no longer exists. The old breadcrumb and row
                            // are unusable; publish a fresh root listing
                            // under a new browse epoch instead of retrying
                            // the deleted path indefinitely.
                            reader_cache::browse::relist_root(sd_library, root, portrait)
                        }
                    }
                })
                .ok()
                .flatten();
            if let Some(listing) = listed {
                self.title_fallback_refusals = 0;
                sd_library.retire_browse_addresses_after_relist();
                host.send_required(&LibraryEvent::FolderListed {
                    request_id: None,
                    browse_epoch: sd_library.browse_epoch(),
                    depth: listing.depth,
                    count: listing.count,
                    books: listing.books,
                    selection: listing.selection,
                });
                request_stale_catalog_refresh(host, sd_library);
                // The index may have become ready before this fallback relist
                // advanced the app's browse epoch. Its earlier readiness event
                // was then ignored as stale, so announce it against the new
                // epoch now that FolderListed has been queued first.
                self.announce_title_index(host, sd_library);
            } else {
                sd_library.restore_browse(checkpoint);
                sd_library.restore_title_fallback_after_failed_relist(anchor);
                // Keep the background obligation alive, with bounded
                // exponential backoff provided by background_attempts().
                self.title_fallback_refusals =
                    self.title_fallback_refusals.saturating_add(1).min(8);
            }
            return;
        }
        if self.catalog_refresh.owed {
            self.catalog_refresh.owed = false;
            host.requeue(StorageCommand::RefreshCatalog);
            return;
        }
        if self.title_adoption_retry {
            // A failed adoption retains the completed index but no command
            // will announce it again on an otherwise idle reader. Let the
            // storage loop's existing backoff govern the next notification.
            self.announce_title_index(host, sd_library);
            return;
        }
        if let Some((book_id, handle, chapter, page)) =
            self.reading_reload_step(sd_library, last_request)
        {
            self.reading_reload_slice(
                card,
                host,
                sd_library,
                font_metrics,
                book_id,
                handle,
                chapter,
                page,
            );
            return;
        }
        if self.title_index_retry_revision != Some(sd_library.title_index_revision()) {
            // The previous failures belonged to an older catalog; a new
            // generation gets a fresh retry budget.
            self.title_index_retry_revision = Some(sd_library.title_index_revision());
            self.title_index_refusals = 0;
        }
        if self
            .title_ready
            .as_ref()
            .is_some_and(|ready| ready.revision != sd_library.title_index_revision())
        {
            self.title_ready = None;
        }
        if self
            .title_job
            .as_ref()
            .is_some_and(|job| job.revision != sd_library.title_index_revision())
        {
            self.title_job = None;
            self.title_index_refusals = 0;
        }
        if !sd_library.title_index_requested() {
            self.title_index_refusals = 0;
        }
        if self.title_index_step_eligible(sd_library, last_request) {
            let validation_only = self.title_job.is_none() && self.metadata_due(sd_library);
            if validation_only {
                // Do not start a second validation pass after a missing/stale
                // snapshot: discovery must get to its final catalog first.
                self.title_index_checked_revision = Some(sd_library.title_index_revision());
            }
            let job = self.title_job.get_or_insert_with(|| TitleJob {
                revision: sd_library.title_index_revision(),
                validation_only,
                job: if validation_only {
                    reader_cache::title_index_disk::IndexJob::validation_only()
                } else {
                    sd_library
                        .title_index_snapshot()
                        .and_then(reader_cache::title_index_disk::Snapshot::from_bytes)
                        .map_or_else(
                            reader_cache::title_index_disk::IndexJob::default,
                            reader_cache::title_index_disk::IndexJob::away_from,
                        )
                },
            });
            let started = Instant::now();
            let io = crate::sd_stats::snapshot();
            let result = card.with_root(|root| job.job.step(root));
            let io = crate::sd_stats::snapshot().since(io);
            bench_log!(
                "bench: title_index action=slice done={} ok={} read_blocks={} write_blocks={} ms={} t_ms={}",
                matches!(result, Ok(Ok(Some(_)))),
                result.as_ref().is_ok_and(|result| result.is_ok()),
                io.read_blocks, io.write_blocks, started.elapsed().as_millis(), Instant::now().as_millis()
            );
            match result {
                Ok(Ok(Some(snapshot))) => {
                    self.title_index_refusals = 0;
                    self.title_ready = Some(ReadyTitleIndex {
                        revision: job.revision,
                        snapshot,
                    });
                    self.title_job = None;
                    self.announce_title_index(host, sd_library);
                }
                Ok(Ok(None)) => {
                    // Do not erase failure history here: a later slice of
                    // this same attempt can hit the same persistent fault.
                }
                Ok(Err(reader_cache::title_index_disk::IndexError::Device)) | Err(_) => {
                    // A failed card read is not proof that an index is absent.
                    // Retry the read-only startup check with bounded backoff;
                    // after repeated refusals let discovery make progress.
                    let read_only = self
                        .title_job
                        .as_ref()
                        .is_some_and(|job| job.validation_only);
                    self.title_job = None;
                    self.title_index_refusals = self.title_index_refusals.saturating_add(1).min(8);
                    if read_only && self.title_index_refusals < 3 {
                        self.title_index_checked_revision = None;
                    }
                }
                Ok(Err(
                    reader_cache::title_index_disk::IndexError::Missing
                    | reader_cache::title_index_disk::IndexError::Invalid,
                )) => {
                    let read_only = self
                        .title_job
                        .as_ref()
                        .is_some_and(|job| job.validation_only);
                    self.title_job = None;
                    self.title_index_refusals = 0;
                    if !read_only {
                        // An invalid catalog cannot support a completed
                        // rebuild. A read-only miss instead defers rebuilding
                        // until the metadata pass has reached its final row.
                        sd_library.stop_title_index_request();
                    }
                }
            }
            return;
        }
        if let Some(request) = last_request {
            if sd_library.set_image_mode(request.image_mode as u8) {
                self.images = IdleImageWork::default();
            }
        }
        let active_relayout_id = host.active_type_relayout_request_id();
        #[cfg(feature = "touch-ui")]
        if self.retire_stale_relayout(active_relayout_id) {
            return;
        }
        // Every step below checks the loaded row, so a rebind a refused
        // read deferred goes first.
        if self.place_rebind_slice(card, host, sd_library) {
            return;
        }
        // The images around the page on screen come before the walk: they
        // are what the next page turn shows. The rest of the book's wait
        // for the walk to end.
        if let Some((index, page, step)) =
            self.image_step_eligible(sd_library, last_request, active_relayout_id)
        {
            let book_id = last_request.map_or(0, |request| request.book_id);
            self.image_slice(card, host, sd_library, book_id, index, page, step);
            return;
        }
        let Some(pending) = self.background_build else {
            // A place waiting on a card that refused a read, with no
            // walk to carry it. Its retry rides this slice instead:
            // a complete cache and a finished walk both leave nothing
            // building, and nothing else would ask again. A stopped
            // place is still held but asks nothing, so this skips it.
            if let Some(waiting) = self
                .pending_place
                .as_ref()
                .filter(|waiting| pending_place_due(waiting, last_request))
            {
                let book_id = waiting.hold.book_id();
                let request_tag = waiting
                    .relayout_request_id
                    .filter(|&id| Some(id) == active_relayout_id)
                    .map_or(0, app_core::loaded_request_tag);
                #[cfg(feature = "touch-ui")]
                let was_place_pending = pending_place_active(&self.pending_place, book_id);
                #[cfg(feature = "touch-ui")]
                let pending_row_identity = Some((waiting.index, waiting.source_identity));
                #[cfg(feature = "touch-ui")]
                let mut salvaged_pointer =
                    self.take_salvaged_relayout_pointer(active_relayout_id, request_tag);
                let resolved = resolve_pending_place(
                    card,
                    host,
                    sd_library,
                    &mut self.pending_place,
                    book_id,
                    last_request,
                    false,
                    &mut self.epub_scratch,
                    font_metrics,
                    &mut self.background_build,
                );
                #[cfg(feature = "touch-ui")]
                if request_tag != 0
                    && matches!(
                        resolved,
                        PlaceOutcome::Fallback(_)
                            | PlaceOutcome::Exhausted
                            | PlaceOutcome::Unreadable
                    )
                {
                    let _ = salvaged_pointer.take();
                    self.abort_relayout_resolution(
                        card,
                        host,
                        sd_library,
                        font_metrics,
                        book_id,
                        request_tag,
                    );
                    return;
                }
                match resolved {
                    PlaceOutcome::Moved(target) | PlaceOutcome::Fallback(target) => {
                        #[cfg(feature = "touch-ui")]
                        if request_tag != 0 {
                            self.finish_relayout_pointer(
                                card,
                                sd_library,
                                active_relayout_id,
                                salvaged_pointer.take(),
                                Some(target),
                            );
                        }
                        slog!(
                            "restore: the place resolved on a later look, page {}",
                            target
                        );
                        host.send_loaded(&LibraryEvent::Loaded {
                            book_id,
                            pages: sd_library.advertised_page_count(),
                            complete: !sd_library.book_index_is_partial(),
                            chapters: sd_library.chapter_count_for_ui(),
                            current_chapter: sd_library.current_chapter(),
                            chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
                            chapter_subsections: reader_cache::store::chapter_subsections_for_event(
                                sd_library,
                            ),
                            position: Some(target),
                            text_replaced: true,
                            request_tag,
                            layout_stamp: Some(app_core::LayoutStamp::for_settings(
                                sd_library.type_settings(),
                                sd_library.portrait(),
                            )),
                            #[cfg(feature = "touch-ui")]
                            place_pending: pending_place_active(&self.pending_place, book_id),
                            #[cfg(feature = "touch-ui")]
                            jump_landing: resolved.jump_landing(),
                        });
                        return;
                    }
                    // The book took its own text with it and gave
                    // nothing back. A `Loaded` here would say it has a
                    // page, which is the one thing it does not have.
                    PlaceOutcome::Unreadable => {
                        host.send_required(&LibraryEvent::BookOpenUnreadable {
                            book_id,
                            request_tag,
                        });
                        return;
                    }
                    PlaceOutcome::Waiting | PlaceOutcome::Exhausted => {
                        #[cfg(feature = "touch-ui")]
                        if was_place_pending
                            && !pending_place_active(&self.pending_place, book_id)
                            && !self.pending_place.as_ref().is_some_and(|w| w.paused_away)
                        {
                            if !pending_row_matches(sd_library, book_id, pending_row_identity) {
                                if let Some(waiting) = self.pending_place.as_mut() {
                                    waiting.relayout_request_id = None;
                                    waiting.deferred_pointer = None;
                                }
                                host.send_required(&LibraryEvent::BookOpenFailed {
                                    book_id,
                                    catalog_mismatch: true,
                                    catalog_epoch: Some(sd_library.catalog_epoch()),
                                    request_tag,
                                });
                                return;
                            }
                            if request_tag != 0 {
                                self.finish_relayout_pointer(
                                    card,
                                    sd_library,
                                    active_relayout_id,
                                    salvaged_pointer.take(),
                                    None,
                                );
                            }
                            host.send_loaded(&LibraryEvent::Loaded {
                                book_id,
                                pages: sd_library.advertised_page_count(),
                                complete: !sd_library.book_index_is_partial(),
                                chapters: sd_library.chapter_count_for_ui(),
                                current_chapter: sd_library.current_chapter(),
                                chapter_pages: reader_cache::store::chapter_pages_for_event(
                                    sd_library,
                                ),
                                chapter_subsections:
                                    reader_cache::store::chapter_subsections_for_event(sd_library),
                                position: None,
                                text_replaced: false,
                                request_tag,
                                layout_stamp: Some(app_core::LayoutStamp::for_settings(
                                    sd_library.type_settings(),
                                    sd_library.portrait(),
                                )),
                                place_pending: false,
                                jump_landing: app_core::JumpLanding::Chosen,
                            });
                            return;
                        }
                        #[cfg(feature = "touch-ui")]
                        self.restore_salvaged_relayout_pointer(
                            active_relayout_id,
                            salvaged_pointer,
                        );
                    }
                }
            }
            // No walk owed, so the slice goes to reading the open
            // book's bytes, which is the other thing this task owes
            // itself and the one that has to wait for the reader to
            // have a page before it starts.
            let open_place = book_build::evidence_place(sd_library);
            // A job follows the book that is open. The reader
            // moving on takes this one with them, half read: the
            // copy they moved to is the one whose bytes are worth
            // having, and the one they left is read again whenever
            // it is opened again.
            if self
                .pending_evidence
                .as_ref()
                .is_some_and(|job| open_place.as_ref() != Some(job.place()))
            {
                self.pending_evidence = None;
            }
            if self.pending_evidence.is_none() {
                if let Some(place) = &open_place {
                    if self.evidence_settled.as_ref() != Some(place) {
                        self.pending_evidence = book_build::evidence_job(sd_library);
                        if self.pending_evidence.is_none() {
                            self.evidence_settled = Some(place.clone());
                        }
                    }
                }
            }
            if let Some(job) = &mut self.pending_evidence {
                let place = job.place().clone();
                match book_build::continue_source_evidence(card, job) {
                    book_build::EvidenceStep::Continued => {}
                    // Settled either way: a copy the card would not
                    // give up is not asked for again in this
                    // session, and a book reopened after one is
                    // asked about afresh.
                    book_build::EvidenceStep::Finished | book_build::EvidenceStep::Abandoned => {
                        self.pending_evidence = None;
                        self.evidence_settled = Some(place);
                    }
                }
                // One source-evidence operation owns this slice even when
                // it finishes or abandons. Never append an EPUB metadata
                // probe to the same card session after evidence I/O.
                return;
            }
            // Discovery is strictly behind book builds, visible image work,
            // position recovery and reading-byte evidence. One catalog row
            // (at most one bounded OPF probe) is handled per idle slice.
            if self.pending_evidence.is_none()
                && self
                    .pending_place
                    .as_ref()
                    .is_none_or(|waiting| !pending_place_due(waiting, last_request))
                && self.metadata_due(sd_library)
            {
                let epoch = sd_library.catalog_epoch();
                if self.metadata.as_ref().is_none_or(|job| job.epoch != epoch) {
                    self.metadata = Some(MetadataDiscovery::new(epoch));
                }
                let Some(job) = self.metadata.as_ref() else {
                    return;
                };
                let row = job.next_row;
                let already_retired = job.retired;
                // Completed provenance is durable. Read a bounded contiguous
                // run of settled records in one session, rather than paying
                // a mount and catalog open for every row on each reboot.
                let settled = card.with_root(|root| {
                    crate::library_sd::skip_settled_catalog_rows(
                        root,
                        row,
                        sd_library.catalog_count(),
                    )
                });
                // A successful catalog open/header check clears only the
                // catalog-level backoff. Preserve the current row's retry
                // budget even when its record read or EPUB probe still fails.
                if matches!(&settled, Ok(Ok(_))) {
                    self.metadata
                        .as_mut()
                        .expect("discovery job")
                        .catalog_failed_reads = 0;
                }
                match settled {
                    Ok(Ok(
                        crate::library_sd::SettledCatalogScan::Next(next)
                        | crate::library_sd::SettledCatalogScan::UnreadableRow(next),
                    )) if next > row => {
                        // Even if the batch stopped on a read error, all
                        // preceding records have been verified as settled.
                        // Retry the unreadable row from its own position.
                        let job = self.metadata.as_mut().expect("discovery job");
                        job.next_row = next;
                        job.rows_skipped += (next - row) as u32;
                        job.failed_reads = 0;
                        if next == sd_library.catalog_count() {
                            bench_log!(
                                "bench: metadata action=complete updated={} skipped={} count={}",
                                job.titles_found,
                                job.rows_skipped,
                                next
                            );
                            if job.retired {
                                sd_library.request_title_index();
                            }
                        }
                        return;
                    }
                    Ok(Ok(crate::library_sd::SettledCatalogScan::Next(_))) => {}
                    Ok(Ok(crate::library_sd::SettledCatalogScan::UnreadableRow(_))) => {
                        let job = self.metadata.as_mut().expect("discovery job");
                        if job.failed_reads < 3 {
                            job.failed_reads += 1;
                            return;
                        }
                        // After four failures at this *particular record*,
                        // leave its provenance unchanged and continue with
                        // later rows. Reboot or rescan can retry it.
                        slog!("metadata: deferred unreadable catalog row {}", row);
                        job.failed_reads = 0;
                        job.rows_skipped += 1;
                        job.next_row += 1;
                        if job.next_row == sd_library.catalog_count() && job.retired {
                            sd_library.request_title_index();
                        }
                        return;
                    }
                    Ok(Err(_)) | Err(_) => {
                        // A failed mount/header/count cannot identify a bad
                        // record. Back off the catalog retry separately; it
                        // does not prove the current row unreadable or use
                        // any of that row's four probe attempts.
                        let job = self.metadata.as_mut().expect("discovery job");
                        job.catalog_failed_reads =
                            job.catalog_failed_reads.saturating_add(1).min(8);
                        return;
                    }
                }
                let mut wrote_or_attempted = false;
                let started = Instant::now();
                let before_io = crate::sd_stats::snapshot();
                let scratch = host.ensure_scratch(&mut self.epub_scratch);
                let outcome = metadata::probe_row(card, row, scratch, || {
                    wrote_or_attempted = true;
                    if !already_retired {
                        // A title can change ordering. Retire the proof and
                        // fence existing browse addresses BEFORE card writes,
                        // then publish a physical-anchor fallback relist.
                        // While Library is visible, its last render owns the
                        // selection: Next/Previous can outpace storage's
                        // browse cursor. Outside Library, that saved browse
                        // cursor still names the physical book picked before
                        // opening it. Preserve it for a later relist rather
                        // than silently selecting another book when the
                        // metadata write retires the resident title order.
                        // An absent resident row never becomes an anchor.
                        let selected = last_request
                            .filter(|request| request.view == AppView::Library)
                            .map(|request| usize::from(request.selection))
                            .unwrap_or_else(|| usize::from(sd_library.browse().selection()));
                        let anchor = selected
                            .checked_sub(sd_library.folder_start())
                            .and_then(|offset| sd_library.folder_rows().get(offset))
                            .cloned();
                        sd_library.title_page_corrupt(anchor);
                    }
                });
                let io = crate::sd_stats::snapshot().since(before_io);
                bench_log!(
                    "bench: metadata action=probe row={} outcome={:?} read_blocks={} write_blocks={} ms={}",
                    row,
                    outcome,
                    io.read_blocks,
                    io.write_blocks,
                    started.elapsed().as_millis()
                );
                let Some(job) = self.metadata.as_mut() else {
                    return;
                };
                if wrote_or_attempted {
                    job.retired = true;
                    // The first write has invalidated any checked index.
                    // Don't try to validate that same retired disk proof again.
                    self.title_index_checked_revision = Some(sd_library.title_index_revision());
                }
                match outcome {
                    ProbeOutcome::Retry if job.failed_reads < 3 => {
                        job.failed_reads += 1;
                        return;
                    }
                    ProbeOutcome::Retry => {
                        slog!("metadata: deferred unreadable row {}", row);
                        job.rows_skipped += 1;
                    }
                    ProbeOutcome::Updated => job.titles_found += 1,
                    ProbeOutcome::Skipped => job.rows_skipped += 1,
                }
                job.failed_reads = 0;
                job.next_row += 1;
                if job.next_row == sd_library.catalog_count() {
                    bench_log!(
                        "bench: metadata action=complete updated={} skipped={} count={}",
                        job.titles_found,
                        job.rows_skipped,
                        job.next_row
                    );
                    if job.retired {
                        sd_library.request_title_index();
                    }
                }
            }
            return;
        };
        // Deliberately not gated on the latest reader request id.
        // Reading normally through a background build issues extends
        // and bumps that id constantly, and every one of them has
        // already passed through `apply_build_outcome`, which is what
        // decides whether the walk survived. The step itself re-checks
        // the catalog row it is building against the card.
        let advertised_before = sd_library.advertised_page_count();
        // Where the reader is now, which is the page each step must
        // leave resident. Protect any provisionally landed jump page (before
        // `display` paints `Render(landed)`) AND any already-resolved target
        // page (`Moved(target)`) until `display`'s `last_request` catches up
        // to that page, so a background slice cannot reload an earlier page's
        // section out from under the first landing paint.
        let protected_landing_page = self
            .pending_place
            .as_ref()
            .filter(|waiting| {
                waiting.hold.book_id() == pending.book_id
                    && !waiting.paused_away
                    && !waiting.fallback_hold
            })
            .and_then(|waiting| {
                if (waiting.relayout_request_id.is_some()
                    && waiting.relayout_request_id == host.active_type_relayout_request_id()
                    && !waiting.stopped)
                    || (waiting.awaiting_landing && !jump_landing_settled(waiting, last_request))
                {
                    Some(waiting.hold.landed())
                } else if let Some(target) = waiting.resolved_page {
                    last_request
                        .is_some_and(|request| {
                            request.book_id == pending.book_id
                                && request.view == AppView::Reading
                                && request.page != target
                        })
                        .then_some(target)
                } else {
                    None
                }
            });
        let reader_page = protected_landing_page.unwrap_or_else(|| {
            last_request
                .filter(|request| {
                    request.book_id == pending.book_id && request.view == AppView::Reading
                })
                .map_or(0, |request| request.page)
        });
        #[cfg(feature = "touch-ui")]
        let active_relayout_build = {
            let active_relayout_id = host.active_type_relayout_request_id();
            self.pending_place
                .as_ref()
                .filter(|waiting| waiting.hold.book_id() == pending.book_id && !waiting.stopped)
                .and_then(|waiting| waiting.relayout_request_id)
                .filter(|&id| Some(id) == active_relayout_id)
        };
        let scratch = host.ensure_scratch(&mut self.epub_scratch);
        let step =
            book_build::continue_book_build(card, sd_library, reader_page, scratch, font_metrics);
        host.note_background_build_step(step);
        let finished = step == book_build::BackgroundStep::Finished;
        match step {
            book_build::BackgroundStep::Continued => {
                // A step that ran clears the budget: it is consecutive
                // failures to begin that mean the card is gone, not a
                // single one somewhere in a minute of building.
                self.background_build = Some(BackgroundBuild {
                    attempts: 0,
                    ..pending
                });
            }
            // Nothing was touched and the walk is re-armed, so it is
            // simply kept — for as long as this book stays open, however
            // long the card is away. A reader at the frontier has no
            // page turn that would provoke a rebuild, which leaves this
            // walk as the only thing that can still raise their page
            // count; there is nothing to hand the job over to. The wait
            // before the next attempt is what makes holding on
            // affordable, and the walk still dies the moment the book
            // changes or its cache is cleared.
            book_build::BackgroundStep::Retry => {
                let attempts = pending.attempts.saturating_add(1);
                #[cfg(feature = "touch-ui")]
                if let Some(relayout_id) = active_relayout_build {
                    if attempts >= RELAYOUT_BUILD_RETRIES {
                        self.abort_relayout_resolution(
                            card,
                            host,
                            sd_library,
                            font_metrics,
                            pending.book_id,
                            app_core::loaded_request_tag(relayout_id),
                        );
                        return;
                    }
                }
                slog!(
                    "storage: background build retry {} in {} ms book_id={}",
                    attempts,
                    app_core::storage_loop::background_retry_delay_ms(attempts),
                    pending.book_id
                );
                self.background_build = Some(BackgroundBuild {
                    attempts,
                    ..pending
                });
            }
            _ => self.background_build = None,
        }
        if sd_library.advertised_page_count() > advertised_before {
            // New pages around the reader, and the rest pass's to find.
            self.images = IdleImageWork::default();
            sd_library.note_book_grew();
        }
        if finished {
            slog!(
                "storage: background build done book_id={} pages={}",
                pending.book_id,
                sd_library.advertised_page_count()
            );
            bench_log!(
                "bench: storage_background_build book_id={} pages={} elapsed_ms={}",
                pending.book_id,
                sd_library.advertised_page_count(),
                pending.started.elapsed().as_millis(),
            );
        }
        // Announcing forces a full repaint, so an abandoned step may
        // never do it: its store may be mid-move and the arena may
        // still hold whatever the builder touched last rather than the
        // page on screen. Silence leaves the panel showing the frame it
        // already has, and the next page turn issues an ordinary extend
        // that reloads properly.
        let announce = match step {
            book_build::BackgroundStep::Abandoned => {
                slog!(
                    "storage: background build abandoned book_id={}",
                    pending.book_id
                );
                false
            }
            // The walk is over, but it grew the book before it broke and
            // left the store whole. Those pages are on the card and the
            // resident index reaches them; only the app's page count is
            // behind, and at the frontier that count is what makes the
            // next-page button do nothing.
            book_build::BackgroundStep::Stopped => {
                slog!(
                    "storage: background build stopped book_id={} pages={}",
                    pending.book_id,
                    sd_library.advertised_page_count()
                );
                app_core::storage_loop::stopped_announce(
                    advertised_before,
                    sd_library.advertised_page_count(),
                    reader_page,
                )
            }
            // Not one page was built, so there is nothing to say and a
            // repaint would only redraw the frontier the reader is
            // already looking at. The walk being kept is the answer
            // here, not the announcement.
            book_build::BackgroundStep::Retry => false,
            book_build::BackgroundStep::Continued | book_build::BackgroundStep::Finished => {
                app_core::storage_loop::background_announce(
                    finished,
                    reader_page,
                    advertised_before,
                )
            }
        };
        // The walk just came further, which is the only thing that
        // can make a waiting place resolvable. Asked here rather than
        // inside the open, because the walk advances one sliced step
        // at a time and the open cannot hold the executor for it.
        #[cfg(feature = "touch-ui")]
        let was_place_pending = pending_place_active(&self.pending_place, pending.book_id);
        #[cfg(feature = "touch-ui")]
        let pending_row_identity = self
            .pending_place
            .as_ref()
            .filter(|w| w.hold.book_id() == pending.book_id)
            .map(|w| (w.index, w.source_identity));
        let request_tag = self
            .pending_place
            .as_ref()
            .filter(|waiting| waiting.hold.book_id() == pending.book_id && !waiting.stopped)
            .and_then(|waiting| waiting.relayout_request_id)
            .filter(|&id| Some(id) == active_relayout_id)
            .map_or(0, app_core::loaded_request_tag);
        #[cfg(feature = "touch-ui")]
        let mut salvaged_pointer =
            self.take_salvaged_relayout_pointer(active_relayout_id, request_tag);
        let resolved_place = resolve_pending_place(
            card,
            host,
            sd_library,
            &mut self.pending_place,
            pending.book_id,
            last_request,
            matches!(
                step,
                book_build::BackgroundStep::Continued | book_build::BackgroundStep::Retry
            ),
            &mut self.epub_scratch,
            font_metrics,
            &mut self.background_build,
        );
        #[cfg(feature = "touch-ui")]
        if request_tag != 0
            && matches!(
                resolved_place,
                PlaceOutcome::Fallback(_) | PlaceOutcome::Exhausted | PlaceOutcome::Unreadable
            )
        {
            let _ = salvaged_pointer.take();
            self.abort_relayout_resolution(
                card,
                host,
                sd_library,
                font_metrics,
                pending.book_id,
                request_tag,
            );
            return;
        }
        #[cfg(feature = "touch-ui")]
        if request_tag != 0
            && step == book_build::BackgroundStep::Abandoned
            && !matches!(
                resolved_place,
                PlaceOutcome::Moved(_) | PlaceOutcome::Unreadable
            )
            && !sd_library.covers_global_page(
                sd_library
                    .loaded_reader_row(pending.book_id)
                    .unwrap_or(usize::MAX),
                reader_page,
            )
        {
            let _ = salvaged_pointer.take();
            self.abort_relayout_resolution(
                card,
                host,
                sd_library,
                font_metrics,
                pending.book_id,
                request_tag,
            );
            return;
        }
        match resolved_place {
            PlaceOutcome::Moved(target) | PlaceOutcome::Fallback(target) => {
                #[cfg(feature = "touch-ui")]
                if request_tag != 0 {
                    self.finish_relayout_pointer(
                        card,
                        sd_library,
                        active_relayout_id,
                        salvaged_pointer.take(),
                        Some(target),
                    );
                }
                slog!(
                    "restore: the place resolved once the book reached it, page {}",
                    target
                );
                host.send_loaded(&LibraryEvent::Loaded {
                    book_id: pending.book_id,
                    pages: sd_library.advertised_page_count(),
                    complete: !sd_library.book_index_is_partial(),
                    chapters: sd_library.chapter_count_for_ui(),
                    current_chapter: sd_library.current_chapter(),
                    chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
                    chapter_subsections: reader_cache::store::chapter_subsections_for_event(
                        sd_library,
                    ),
                    position: Some(target),
                    text_replaced: true,
                    request_tag,
                    layout_stamp: Some(app_core::LayoutStamp::for_settings(
                        sd_library.type_settings(),
                        sd_library.portrait(),
                    )),
                    #[cfg(feature = "touch-ui")]
                    place_pending: pending_place_active(&self.pending_place, pending.book_id),
                    #[cfg(feature = "touch-ui")]
                    jump_landing: resolved_place.jump_landing(),
                });
                return;
            }
            // Nothing of this book is resident any more, so the
            // announcement the walk was about to make would report an
            // empty store as a book with a page in it.
            PlaceOutcome::Unreadable => {
                host.send_required(&LibraryEvent::BookOpenUnreadable {
                    book_id: pending.book_id,
                    request_tag,
                });
                return;
            }
            PlaceOutcome::Waiting | PlaceOutcome::Exhausted => {}
        }
        #[cfg(feature = "touch-ui")]
        if was_place_pending
            && !pending_place_active(&self.pending_place, pending.book_id)
            && !self.pending_place.as_ref().is_some_and(|w| w.paused_away)
            && !pending_row_matches(sd_library, pending.book_id, pending_row_identity)
        {
            if let Some(waiting) = self.pending_place.as_mut() {
                waiting.relayout_request_id = None;
                waiting.deferred_pointer = None;
            }
            host.send_required(&LibraryEvent::BookOpenFailed {
                book_id: pending.book_id,
                catalog_mismatch: true,
                catalog_epoch: Some(sd_library.catalog_epoch()),
                request_tag,
            });
            return;
        }
        #[cfg(feature = "touch-ui")]
        let relayout_settled = was_place_pending
            && (step != book_build::BackgroundStep::Abandoned || request_tag != 0)
            && !pending_place_active(&self.pending_place, pending.book_id)
            && !self.pending_place.as_ref().is_some_and(|w| w.paused_away);
        #[cfg(feature = "touch-ui")]
        if relayout_settled && request_tag != 0 {
            self.finish_relayout_pointer(
                card,
                sd_library,
                active_relayout_id,
                salvaged_pointer.take(),
                None,
            );
        } else {
            #[cfg(feature = "touch-ui")]
            self.restore_salvaged_relayout_pointer(active_relayout_id, salvaged_pointer);
        }
        #[cfg(feature = "touch-ui")]
        let announce = announce || relayout_settled;
        if announce {
            // `position: None` — the book grew, the reader did not
            // move, and adopting a page here would yank them.
            host.send_loaded(&LibraryEvent::Loaded {
                book_id: pending.book_id,
                pages: sd_library.advertised_page_count(),
                complete: !sd_library.book_index_is_partial(),
                chapters: sd_library.chapter_count_for_ui(),
                current_chapter: sd_library.current_chapter(),
                chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
                chapter_subsections: reader_cache::store::chapter_subsections_for_event(sd_library),
                position: None,
                // The step reloaded the reader's section on its way
                // out, and this announce is only reached when the
                // repaint is the point of it (`background_announce`).
                text_replaced: true,
                request_tag,
                layout_stamp: Some(app_core::LayoutStamp::for_settings(
                    sd_library.type_settings(),
                    sd_library.portrait(),
                )),
                #[cfg(feature = "touch-ui")]
                place_pending: pending_place_active(&self.pending_place, pending.book_id),
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
            });
        }
    }

    #[cfg(feature = "touch-ui")]
    #[inline(never)]
    fn abort_relayout_resolution(
        &mut self,
        card: &mut impl Card,
        host: &mut impl Host,
        sd_library: &mut ReaderStore,
        font_metrics: &mut crate::custom_font::MetricCache,
        book_id: u32,
        request_tag: u16,
    ) {
        self.background_build = None;
        let rollback = self
            .pending_place
            .as_mut()
            .and_then(|w| w.rollback_layout.take());
        if let Some(waiting) = self.pending_place.as_mut() {
            waiting.stopped = true;
            waiting.canceled_relayout = true;
            waiting.relayout_request_id = None;
            waiting.deferred_pointer = None;
        }
        recover_relayout_rollback(
            card,
            host,
            sd_library,
            &mut self.epub_scratch,
            font_metrics,
            &mut self.pending_place,
            &mut self.background_build,
            rollback,
            book_id,
            request_tag,
        );
    }

    #[cfg(feature = "touch-ui")]
    fn retire_stale_relayout(&mut self, active_relayout_id: Option<u32>) -> bool {
        let stale = self.pending_place.as_ref().is_some_and(|waiting| {
            !waiting.stopped
                && waiting
                    .relayout_request_id
                    .is_some_and(|id| active_relayout_id != Some(id))
        });
        if !stale {
            return false;
        }
        if let Some(waiting) = self.pending_place.as_mut() {
            waiting.stopped = true;
            waiting.canceled_relayout = true;
            waiting.relayout_request_id = None;
            waiting.deferred_pointer = None;
        }
        self.background_build = None;
        self.images = IdleImageWork::default();
        true
    }

    #[cfg(feature = "touch-ui")]
    fn take_salvaged_relayout_pointer(
        &mut self,
        active_relayout_id: Option<u32>,
        request_tag: u16,
    ) -> Option<PersistedAppState> {
        if request_tag == 0 {
            return None;
        }
        self.pending_place
            .as_mut()
            .filter(|w| {
                w.relayout_request_id.is_some() && w.relayout_request_id == active_relayout_id
            })
            .and_then(|w| w.deferred_pointer.take())
    }

    #[cfg(feature = "touch-ui")]
    fn restore_salvaged_relayout_pointer(
        &mut self,
        active_relayout_id: Option<u32>,
        salvaged: Option<PersistedAppState>,
    ) {
        let Some(state) = salvaged else {
            return;
        };
        if let Some(waiting) = self.pending_place.as_mut().filter(|w| {
            !w.stopped
                && w.relayout_request_id.is_some()
                && w.relayout_request_id == active_relayout_id
        }) {
            waiting.deferred_pointer = Some(state);
        }
    }

    #[cfg(feature = "touch-ui")]
    fn finish_relayout_pointer(
        &mut self,
        card: &mut impl Card,
        sd_library: &mut ReaderStore,
        active_relayout_id: Option<u32>,
        salvaged: Option<PersistedAppState>,
        landed_page: Option<u32>,
    ) {
        let from_waiting = self
            .pending_place
            .as_mut()
            .filter(|w| {
                w.relayout_request_id.is_some() && w.relayout_request_id == active_relayout_id
            })
            .and_then(|waiting| {
                waiting.relayout_request_id = None;
                waiting.deferred_pointer.take()
            });
        let Some(mut state) = from_waiting.or(salvaged) else {
            return;
        };
        if let Some(page) = landed_page {
            state.screen = page;
        }
        sd_library.set_image_mode(state.image_mode);
        let record = record_for_persisted(sd_library, state);
        let stored = book_build::store_global_state(card, record);
        self.pending_settings = None;
        if stored {
            self.pending_progress = None;
            self.pending_progress_global_only = false;
            self.last_progress_write = Some(Instant::now());
        } else {
            self.pending_progress = Some(record);
            self.pending_progress_global_only = true;
        }
    }
}

#[cfg(feature = "touch-ui")]
#[inline(never)]
#[expect(clippy::too_many_arguments)] // Rollback context passed directly across card, host, store, scratch, and pending sinks.
fn recover_relayout_rollback(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
    font_metrics: &mut crate::custom_font::MetricCache,
    pending_place: &mut Option<PendingPlace>,
    background_build: &mut Option<BackgroundBuild>,
    rollback: Option<(u16, display::font::TypeSettings, bool, u32)>,
    book_id: u32,
    request_tag: u16,
) {
    let Some((old_index, old_ts, old_portrait, old_page)) = rollback else {
        host.send_required(&LibraryEvent::BookOpenFailed {
            book_id,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag,
        });
        return;
    };
    book_build::adopt_layout(card, sd_library, font_metrics, old_ts, old_portrait);
    if old_ts.family == display::font::FontFamily::Custom && !sd_library.custom_font_available() {
        *background_build = None;
        if sd_library.reader_status() != BookLoadStatus::Error
            || sd_library.loaded_index != Some(usize::from(old_index))
        {
            sd_library.finish_book_load(usize::from(old_index), 0, BookLoadStatus::Error);
        }
        host.send_required(&LibraryEvent::BookOpenUnreadable {
            book_id,
            request_tag,
        });
        return;
    }
    let mut bg = None;
    let loaded = sd_library.covers_global_page(usize::from(old_index), old_page)
        || load_target_page(
            card,
            host,
            sd_library,
            old_index,
            old_page,
            book_id,
            epub_scratch,
            font_metrics,
            &mut bg,
        );
    if loaded
        && sd_library.covers_global_page(usize::from(old_index), old_page)
        && sd_library.reader_status() == BookLoadStatus::Ready
    {
        *background_build = bg;
        if let Some(waiting) = pending_place.as_mut() {
            waiting.hold = app_core::storage_loop::PlaceHold::new(book_id, old_page);
            waiting.resolved_page = None;
        }
        host.send_required(&LibraryEvent::BookOpenFailed {
            book_id,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag,
        });
    } else {
        *background_build = None;
        if sd_library.reader_status() != BookLoadStatus::Error
            || sd_library.loaded_index != Some(usize::from(old_index))
        {
            sd_library.finish_book_load(usize::from(old_index), 0, BookLoadStatus::Error);
        }
        host.send_required(&LibraryEvent::BookOpenUnreadable {
            book_id,
            request_tag,
        });
    }
}

/// The identity of the pack a typeface byte names in the list in hand.
fn named_font_pack(sd_library: &ReaderStore, typeface: u8) -> Option<u64> {
    match display::font::typeface_from_u8(typeface) {
        Some((display::font::FontFamily::Custom, pack)) => {
            Some(sd_library.font_pack_identity(pack))
        }
        _ => None,
    }
}

/// Put a state the app sent into the pack list in hand. One sent before the
/// app heard of a rescan names its pack by the list before it. A place that
/// has changed hands since reads as Literata, as it will in the app once the
/// app hears.
fn settle_typeface(library: &mut ReaderStore, state: &mut PersistedAppState) {
    use display::font::{typeface_from_u8, FontFamily};
    // Any typeface but Literata is one the reader picked since the boot that
    // could not list the saved pack, so that pack is no longer their choice.
    if state.font_family != FontFamily::Literata as u8 {
        library.set_unlisted_font_pack(None);
    }
    if let Some((FontFamily::Custom, pack)) = typeface_from_u8(state.font_family) {
        if !library.font_place_kept(state.font_list, pack) {
            state.font_family = FontFamily::Literata as u8;
        }
    }
    state.font_list = library.font_list();
}

/// Put an open the app sent into the pack list in hand, as
/// [`settle_typeface`] does a state. One that names a place that has changed
/// hands since is set in Literata, at the place saved on the card: the page
/// it carries was counted in the pack it names. The pointer it writes then
/// names no pack, where it would have named the one that took the place.
fn settle_open_typeface(library: &ReaderStore, command: &mut StorageCommand) {
    use display::font::FontFamily;
    if let StorageCommand::OpenBook {
        type_settings,
        font_list,
        resolve_place,
        ..
    } = command
    {
        if type_settings.family == FontFamily::Custom
            && !library.font_place_kept(*font_list, type_settings.pack)
        {
            slog!("storage: open set in Literata; its font pack left its place");
            type_settings.family = FontFamily::Literata;
            type_settings.pack = 0;
            *font_list = 0;
            *resolve_place = true;
        }
    }
}

/// Lists the card's font packs again and tells the app what moved. The page
/// owed to the card has to land first, while the list it was counted in is
/// still the one in hand.
fn rescan_font_packs(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    font_metrics: &mut crate::custom_font::MetricCache,
    pending_settings: &mut Option<PersistedAppState>,
    #[cfg(feature = "touch-ui")] pending_place: &mut Option<PendingPlace>,
) {
    let owed = pending_settings
        .as_ref()
        .and_then(|settings| named_font_pack(sd_library, settings.font_family));
    let kept = book_build::scan_font_packs(card, sd_library, font_metrics);
    // Settings still owed to the card name their pack by place in the list
    // just replaced. They follow the pack, or drop it when it is gone.
    if let (Some(settings), Some(identity)) = (pending_settings.as_mut(), owed) {
        settings.font_family = match sd_library.font_pack_index(identity) {
            Some(pack) => display::font::typeface_to_u8(display::font::FontFamily::Custom, pack),
            None => display::font::FontFamily::Literata as u8,
        };
        settings.font_list = sd_library.font_list();
    }
    // A relayout's way back names its pack by place in the list just replaced.
    #[cfg(feature = "touch-ui")]
    if let Some((_, settings, _, _)) = pending_place
        .as_mut()
        .and_then(|waiting| waiting.rollback_layout.as_mut())
    {
        if settings.family == display::font::FontFamily::Custom
            && !app_core::font_pack_kept(kept, settings.pack)
        {
            settings.pack = display::font::LOST_FONT_PACK;
        }
    }
    host.send_required(&LibraryEvent::CustomFont {
        count: sd_library.font_pack_count(),
        kept,
        list: sd_library.font_list(),
    });
}

/// What [`retire_relayout_after_scan`] still owes the card once the wait is
/// stopped.
#[cfg(feature = "touch-ui")]
struct RelayoutRollback {
    layout: Option<(u16, display::font::TypeSettings, bool, u32)>,
    book_id: u32,
    request_id: u32,
}

#[cfg(feature = "touch-ui")]
#[expect(clippy::too_many_arguments)] // Post-scan relayout retirement borrows card, host, store, fonts, epoch, and pending sinks.
fn retire_relayout_after_scan(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    font_metrics: &mut crate::custom_font::MetricCache,
    epoch_before: u32,
    pending_place: &mut Option<PendingPlace>,
    background_build: &mut Option<BackgroundBuild>,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
) {
    let Some(rollback) = stop_relayout_after_scan(
        host,
        sd_library,
        epoch_before,
        pending_place,
        background_build,
        true,
    ) else {
        return;
    };
    recover_relayout_rollback(
        card,
        host,
        sd_library,
        epub_scratch,
        font_metrics,
        pending_place,
        background_build,
        rollback.layout,
        rollback.book_id,
        app_core::loaded_request_tag(rollback.request_id),
    );
}

/// Stop a relayout the catalog or the font no longer supports, without the
/// card. With `may_roll_back`, a relayout that only lost its font is returned
/// for the caller to roll back; every other one is answered here.
#[cfg(feature = "touch-ui")]
fn stop_relayout_after_scan(
    host: &mut impl Host,
    sd_library: &ReaderStore,
    epoch_before: u32,
    pending_place: &mut Option<PendingPlace>,
    background_build: &mut Option<BackgroundBuild>,
    may_roll_back: bool,
) -> Option<RelayoutRollback> {
    let waiting = pending_place.as_ref()?;
    let request_id = waiting.relayout_request_id?;
    let catalog_changed = sd_library.catalog_epoch() != epoch_before
        || !pending_row_matches(
            sd_library,
            waiting.hold.book_id(),
            Some((waiting.index, waiting.source_identity)),
        );
    // A layout set in a pack the card no longer has at that place, or a
    // pointer waiting to name one.
    let custom = display::font::FontFamily::Custom;
    let custom_lost = (sd_library.type_settings().family == custom
        && !sd_library.custom_font_available())
        || waiting.deferred_pointer.is_some_and(|pointer| {
            matches!(
                display::font::typeface_from_u8(pointer.font_family),
                Some((family, pack)) if family == custom && pack >= sd_library.font_pack_count()
            )
        });
    if !catalog_changed && !custom_lost {
        return None;
    }
    let book_id = waiting.hold.book_id();
    let rollback = if !catalog_changed {
        pending_place
            .as_mut()
            .and_then(|w| w.rollback_layout.take())
    } else {
        None
    };
    if let Some(waiting) = pending_place.as_mut() {
        waiting.stopped = true;
        waiting.canceled_relayout = true;
        waiting.relayout_request_id = None;
        waiting.deferred_pointer = None;
        waiting.rollback_layout = None;
    }
    *background_build = None;
    if !catalog_changed && may_roll_back {
        return Some(RelayoutRollback {
            layout: rollback,
            book_id,
            request_id,
        });
    }
    // Required so even if Scanned is dropped under queue pressure, app-task
    // releases its TypeRelayout hold, input gate, and deferred sleep gate.
    host.send_required(&LibraryEvent::BookOpenFailed {
        book_id,
        catalog_mismatch: catalog_changed,
        catalog_epoch: catalog_changed.then(|| sd_library.catalog_epoch()),
        request_tag: app_core::loaded_request_tag(request_id),
    });
    None
}

/// The page the reader is on in `book_id`, or `None` when no Reading render
/// says they are in that book at all.
///
/// Kept apart from a page number on purpose. A place waiting on a book the
/// reader has left must stop asking rather than be matched against the page
/// it happened to land on, and the provisional landing is page 0. It stays
/// held, so the save that leaving makes cannot write that page over it.
/// Decodes the images the page about to be announced shows, for its
/// orientation (see [`image_session::decode_page_images`]). False when a
/// press, or a newer request than `request_id`, abandoned the wait. Out of
/// line, so the storage dispatcher's frame, on the deepest build path, does
/// not carry it.
#[inline(never)]
fn page_images_ready(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
    index: usize,
    page: u32,
    request_id: u32,
) -> bool {
    if !sd_library.book_has_images() {
        return true;
    }
    let scratch = host.ensure_scratch(epub_scratch);
    let presses = host.button_presses();
    let gives_way =
        || host.button_presses() != presses || host.latest_reader_request_id() != request_id;
    image_session::decode_page_images(card, sd_library, index, page, scratch, &gives_way)
}

pub fn reader_page_of(last_request: Option<RenderRequest>, book_id: u32) -> Option<u32> {
    last_request
        .filter(|request| request.book_id == book_id && request.view == AppView::Reading)
        .map(|request| request.page)
}

/// Same-book page-turn progress is coalesced: at most one durable state write
/// per this interval, with a guaranteed flush before display sleep. A
/// battery pull can lose at most this many seconds of reading position.
pub const PROGRESS_WRITE_MIN_SECS: u64 = 15;

/// Try a waiting place against the pagination the last slice left behind.
///
/// `Some(page)` once the place resolves and the reader is still standing
/// where the open put them: they asked to resume, so moving them to the place
/// they asked for is finishing that, and a reader who has turned a page has
/// chosen somewhere else.
///
/// Liveness comes from the walk's own step rather than from the page count: a
/// spine item that renders nothing advances the cursor and adds no pages, so
/// counting pages would drop the place one empty item short of its target.
#[expect(clippy::too_many_arguments)] // The slice's whole world: the card, the store, the place, and the walk it waits on
fn resolve_pending_place(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    pending_place: &mut Option<PendingPlace>,
    book_id: u32,
    last_request: Option<RenderRequest>,
    walk_alive: bool,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
    font_metrics: &mut crate::custom_font::MetricCache,
    background_build: &mut Option<BackgroundBuild>,
) -> PlaceOutcome {
    let Some(waiting) = pending_place.as_ref() else {
        return PlaceOutcome::Waiting;
    };
    if waiting.hold.book_id() != book_id {
        // A place left over from a book the reader has moved on from. Its
        // walk belongs to that open, and this one will not carry it.
        *pending_place = None;
        return PlaceOutcome::Waiting;
    }
    if waiting.stopped {
        // Done asking. Still held, so a save cannot write the held page over
        // the place, and only a save at another page ends it: the page last
        // drawn can still be the one this task just moved the reader off.
        return PlaceOutcome::Waiting;
    }
    let scoped_relayout = waiting.relayout_request_id.is_some()
        && waiting.relayout_request_id == host.active_type_relayout_request_id();
    if waiting.relayout_request_id.is_some() && !scoped_relayout {
        // The app canceled this request. Keep its persistence guard, but do
        // not resolve the old request into a newer reading session.
        if let Some(waiting) = pending_place.as_mut() {
            waiting.stopped = true;
            waiting.relayout_request_id = None;
            #[cfg(feature = "touch-ui")]
            {
                waiting.deferred_pointer = None;
            }
        }
        return PlaceOutcome::Waiting;
    }
    let reader_page = if scoped_relayout {
        Some(waiting.hold.landed())
    } else {
        reader_page_of(last_request, book_id)
    };
    if waiting.awaiting_landing {
        // A jump may resolve to `landed` before `app_task` folds `Loaded`
        // and `display` processes its `Render`. Ignore stale pre-jump
        // frames (`Reading` at another page or `Chapters` overlay), while
        // letting non-reading shell screens (`Home`, `Library`, `Settings`,
        // `Wireless`) pause the wait rather than wedging it indefinitely.
        if jump_landing_settled(waiting, last_request) {
            if let Some(waiting) = pending_place.as_mut() {
                waiting.awaiting_landing = false;
            }
        } else {
            return PlaceOutcome::Waiting;
        }
    }
    let Some(waiting) = pending_place.as_ref() else {
        return PlaceOutcome::Waiting;
    };
    // `None` is nobody reading this book, which is not the same as somebody
    // reading its first page. Collapsing the two lets a place fire into a
    // book the reader has left, because the provisional landing is page 0.
    //
    // Done asking, but still held: the landing is still nobody's choice, and
    // a Library pick's close-out or a settings save would write it over the
    // place. A return from Home or the Library reopens the book and arms a
    // fresh wait; one from the chapter list is an extend and inherits this.
    let Some(reader_page) = reader_page else {
        if let Some(waiting) = pending_place.as_mut() {
            waiting.stopped = true;
            waiting.paused_away = true;
        }
        return PlaceOutcome::Waiting;
    };
    if reader_page != waiting.hold.landed() {
        // The reader moved. Whatever they are reading now is a better answer
        // than where they left off last time.
        *pending_place = None;
        return PlaceOutcome::Waiting;
    }
    // The row is about to be dereferenced, so it has to still be the book this
    // place was read from.
    let row_holds_it = sd_library.loaded_reader_row(book_id) == Some(waiting.index as usize)
        && sd_library
            .catalog_entry(waiting.index as usize)
            .is_some_and(|entry| (entry.source_hash, entry.byte_size) == waiting.source_identity);
    if !row_holds_it {
        slog!("restore: the row this place was waiting on holds another book");
        *pending_place = None;
        return PlaceOutcome::Waiting;
    }
    let index = waiting.index;
    let landed = waiting.hold.landed();
    let place = waiting.place;
    match book_build::resolve_place(card, sd_library, index as usize, place) {
        book_build::PlaceTarget::Page(target) => {
            let outcome = resolve_deferred_landing(target, landed, |page| {
                load_target_page(
                    card,
                    host,
                    sd_library,
                    index,
                    page,
                    book_id,
                    epub_scratch,
                    font_metrics,
                    background_build,
                )
            });
            if let PlaceOutcome::Moved(page) = outcome {
                // Keep the provisional page held until the app accepts this
                // move. A chosen chapter's target, unlike a restored saved
                // place, can replace the old durable position.
                if let Some(waiting) = pending_place.as_mut() {
                    if !waiting.chosen {
                        waiting.hold.settled_on(page);
                    }
                    waiting.resolved_page = Some(page);
                    waiting.stopped = true;
                }
                return outcome;
            }
            // Count a refused target even when its recovery page loaded.
            let mut exhausted = false;
            if let Some(waiting) = pending_place.as_mut() {
                waiting.refusals = waiting.refusals.saturating_add(1);
                if waiting.refusals >= PLACE_READ_REFUSALS {
                    slog!("restore: the place's section kept refusing; leaving the reader put");
                    waiting.stopped = true;
                    exhausted = true;
                }
            }
            match outcome {
                PlaceOutcome::Fallback(page) => {
                    // Nobody chose this page: keep both the old and the
                    // recovered page held until the app accepts the move.
                    if let Some(waiting) = pending_place.as_mut() {
                        waiting.hold.settled_on(page);
                        waiting.resolved_page = Some(page);
                        waiting.stopped = true;
                    }
                    outcome
                }
                PlaceOutcome::Unreadable => {
                    #[cfg(feature = "touch-ui")]
                    preserve_relayout_after_unreadable_place(pending_place, scoped_relayout);
                    #[cfg(not(feature = "touch-ui"))]
                    {
                        *pending_place = None;
                    }
                    PlaceOutcome::Unreadable
                }
                PlaceOutcome::Waiting | PlaceOutcome::Exhausted => {
                    if exhausted {
                        PlaceOutcome::Exhausted
                    } else {
                        PlaceOutcome::Waiting
                    }
                }
                PlaceOutcome::Moved(_) => outcome,
            }
        }
        // Still short of it. Worth waiting only while a walk is coming: once
        // it has finished or stopped, no later slice will reach the place.
        book_build::PlaceTarget::Extend(_) if walk_alive => PlaceOutcome::Waiting,
        // And with no walk coming, done asking but still held, as a card that
        // keeps refusing leaves it: the place is on the card and this open
        // could not reach it, which is no reason for a save at the landing
        // page to overwrite it. A book capped at the spine or section limit
        // is partial for good, so a place in or past the last section it
        // built lands here on every open.
        book_build::PlaceTarget::Extend(_) => {
            if let Some(waiting) = pending_place.as_mut() {
                waiting.stopped = true;
            }
            PlaceOutcome::Exhausted
        }
        // The card refused a read, which says nothing about the place, so the
        // remedy is to ask again. Counted, because a card that keeps refusing
        // would otherwise be asked forever; giving up costs this session's
        // resume and nothing else, since the place itself is on the card and
        // the next open reads it again.
        book_build::PlaceTarget::Unavailable => {
            let mut exhausted = false;
            if let Some(waiting) = pending_place.as_mut() {
                waiting.refusals = waiting.refusals.saturating_add(1);
                if waiting.refusals >= PLACE_READ_REFUSALS {
                    slog!("restore: the card kept refusing the place; leaving the reader put");
                    waiting.stopped = true;
                    exhausted = true;
                }
            }
            if exhausted {
                PlaceOutcome::Exhausted
            } else {
                PlaceOutcome::Waiting
            }
        }
        // Nothing to reach, so nothing to hold.
        book_build::PlaceTarget::Keep => {
            *pending_place = None;
            PlaceOutcome::Waiting
        }
    }
}

/// Bring a resolved page's text into the store, and say whether it arrived.
///
/// The answer is the store's own, not the build's: a build can report it did
/// what it could and leave the page short of resident, and the only thing
/// worth acting on is whether the page can be drawn now.
#[expect(clippy::too_many_arguments)] // The load's whole world: the card, the store, the page, and the walk it may start
fn load_target_page(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    index: u16,
    target: u32,
    book_id: u32,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
    font_metrics: &mut crate::custom_font::MetricCache,
    background_build: &mut Option<BackgroundBuild>,
) -> bool {
    if sd_library.covers_global_page(index as usize, target) {
        return true;
    }
    let scratch = host.ensure_scratch(epub_scratch);
    let outcome = book_build::build_or_load_book_cache(
        card,
        sd_library,
        index as usize,
        0,
        target as usize,
        scratch,
        font_metrics,
    );
    apply_build_outcome(background_build, outcome, book_id);
    sd_library.covers_global_page(index as usize, target)
}

/// Keep the rollback snapshot when `PlaceOutcome::Unreadable` strikes on the
/// same slice whose final refusal flipped `waiting.stopped = true`.
#[cfg(feature = "touch-ui")]
fn preserve_relayout_after_unreadable_place(
    pending_place: &mut Option<PendingPlace>,
    scoped_relayout: bool,
) {
    if scoped_relayout
        && pending_place
            .as_ref()
            .is_some_and(|waiting| waiting.rollback_layout.is_some())
    {
        if let Some(waiting) = pending_place.as_mut() {
            waiting.stopped = true;
        }
    } else {
        *pending_place = None;
    }
}

/// Put some page of this book under the reader, weakening the position until
/// one lands.
///
/// A saved place that cannot be restored is a worse position, not a different
/// book. The reader chose this one, so the ladder stays inside it: the page
/// the open was landing on, then the start of the book. `None` is a book that
/// would give up no page at all, the one thing that makes an open unreadable.
///
/// Answers with the page rather than acting on it, because the two callers do
/// different things with it and must not drift apart about how they got there:
/// an open resolves its transaction, a background slice tells the app.
#[expect(clippy::too_many_arguments)] // The open's whole world: the card, the store, the transaction, and the page it is trying to reach
fn settle_on_a_readable_page(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    index: u16,
    landing: u32,
    book_id: u32,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
    font_metrics: &mut crate::custom_font::MetricCache,
    background_build: &mut Option<BackgroundBuild>,
) -> Option<u32> {
    settle_readable_page(landing, |page| {
        load_target_page(
            card,
            host,
            sd_library,
            index,
            page,
            book_id,
            epub_scratch,
            font_metrics,
            background_build,
        )
    })
}

/// Shared recovery ladder, with the actual page load supplied by the caller.
fn settle_readable_page(landing: u32, mut load: impl FnMut(u32) -> bool) -> Option<u32> {
    for page in [landing, 0] {
        if load(page) {
            if page != landing {
                slog!("restore: falling back to the start of the book");
            }
            return Some(page);
        }
    }
    slog!("restore: no page of this book would load");
    None
}

/// Resolve the requested page first; page zero is a fallback only when
/// recovery rather than the requested load selected it. Reuse the open's
/// recovery ladder so a refusal does not leave the text buffer empty.
fn resolve_deferred_landing(
    target: u32,
    landing: u32,
    mut load: impl FnMut(u32) -> bool,
) -> PlaceOutcome {
    if load(target) {
        return PlaceOutcome::Moved(target);
    }
    slog!("restore: the place resolved and its section would not load");
    match settle_readable_page(landing, load) {
        Some(page) if page == landing => PlaceOutcome::Waiting,
        Some(page) => PlaceOutcome::Fallback(page),
        None => PlaceOutcome::Unreadable,
    }
}

/// Recovery after an already failed chapter target load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JumpRecovery {
    Origin(u32),
    Start,
}

fn recover_jump_landing(
    target: u32,
    origin: Option<u32>,
    mut load: impl FnMut(u32) -> bool,
) -> Option<JumpRecovery> {
    if let Some(page) = origin {
        if load(page) {
            return Some(JumpRecovery::Origin(page));
        }
    }
    // A failed attempt at a different origin is a new card operation.
    // Retry zero even when it was the original requested target.
    if (target != 0 || origin.is_some_and(|page| page != target)) && load(0) {
        Some(JumpRecovery::Start)
    } else {
        None
    }
}

/// What a slice's look at a waiting place came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceOutcome {
    /// The reader belongs on this page now.
    Moved(u32),
    /// The requested and provisional pages failed; recovered to page zero.
    Fallback(u32),
    /// Nothing to tell the app: the place is still waiting, or it is gone, or
    /// the reader is already where it settled.
    Waiting,
    /// Anchor resolution gave up after exhausting refusals or reaching the end
    /// of a non-extending build without locating the place.
    Exhausted,
    /// The book gave up no page at all. Not a position any more: the text the
    /// reader is looking at is gone with it.
    Unreadable,
}

#[cfg(feature = "touch-ui")]
impl PlaceOutcome {
    fn jump_landing(self) -> app_core::JumpLanding {
        if matches!(self, Self::Fallback(_)) {
            app_core::JumpLanding::Fallback
        } else {
            app_core::JumpLanding::Chosen
        }
    }
}

/// A stored place the open could not turn into a page yet, or one it did
/// turn into a page the reader has not left.
///
/// The page a place names lives in pagination that a progressive build has
/// yet to reach, and reaching it is the background walk's job, one sliced
/// step at a time. So the open finishes where it can and the place waits here
/// for the walk to come far enough, rather than a second pagination driver
/// running inside the open and holding the executor through a minute of
/// building.
#[cfg(feature = "touch-ui")]
fn pending_place_active(pending_place: &Option<PendingPlace>, book_id: u32) -> bool {
    pending_place
        .as_ref()
        .is_some_and(|waiting| !waiting.stopped && waiting.hold.book_id() == book_id)
}

#[cfg(feature = "touch-ui")]
fn pending_row_matches(
    sd_library: &ReaderStore,
    book_id: u32,
    identity: Option<(u16, (u32, u32))>,
) -> bool {
    identity.is_some_and(|(index, source_identity)| {
        sd_library.loaded_reader_row(book_id) == Some(index as usize)
            && sd_library
                .catalog_entry(index as usize)
                .is_some_and(|entry| (entry.source_hash, entry.byte_size) == source_identity)
    })
}

fn jump_landing_settled(waiting: &PendingPlace, last_request: Option<RenderRequest>) -> bool {
    let Some(req) = last_request else {
        return false;
    };
    match req.view {
        AppView::Reading => {
            if req.book_id != waiting.hold.book_id() {
                return true;
            }
            if req.page != waiting.hold.landed() {
                return false;
            }
            #[cfg(feature = "touch-ui")]
            {
                req.reading_overlay.is_none() || req.touch_reading_hub.place_pending()
            }
            #[cfg(not(feature = "touch-ui"))]
            {
                req.reading_overlay.is_none()
            }
        }
        AppView::Chapters => false,
        AppView::Home | AppView::Library | AppView::Settings | AppView::Wireless => true,
    }
}

fn rebind_pending_place_row(
    sd_library: &ReaderStore,
    pending_place: &mut Option<PendingPlace>,
    book_id: u32,
    row: usize,
) {
    let Some(waiting) = pending_place.as_mut() else {
        return;
    };
    if waiting.hold.book_id() == book_id
        && waiting.source_identity == source_identity(sd_library, book_id)
        && sd_library.loaded_reader_row(book_id) == Some(row)
    {
        waiting.index = row as u16;
        waiting.rebind_owed = false;
    }
}

fn pending_place_due(waiting: &PendingPlace, last_request: Option<RenderRequest>) -> bool {
    !waiting.stopped && (!waiting.awaiting_landing || jump_landing_settled(waiting, last_request))
}

pub struct PendingPlace {
    /// The book and page this place is holding the card's copy against.
    hold: app_core::storage_loop::PlaceHold,
    index: u16,
    /// What the row held when this was armed, checked again before the row is
    /// dereferenced. A rescan reorders rows, and `book_id` is the row number,
    /// so neither it nor the hold moves when another copy takes the index.
    /// Resolving then reads this anchor against that copy's pagination. Same
    /// fence `BookBuildResume::belongs_to` puts on a suspended walk, for the
    /// same reason.
    source_identity: (u32, u32),
    place: book_build::SavedPlace,
    /// How many times the card has refused a read of this place.
    refusals: u8,
    /// Set when the asking is over: the restore reached the place's page, the
    /// refusals ran out, the restore settled the reader on a page nobody
    /// chose, the reader left Reading without turning a page, or no walk is
    /// coming to reach the place. The place stays here so a progress save
    /// still cannot write that page over the stored one, and the settle
    /// slices stop being scheduled for it.
    stopped: bool,
    /// Stopped solely because the reader left Reading. A fenced exact return
    /// may resume this wait, but not one that reached its target or exhausted
    /// its retry budget.
    paused_away: bool,
    /// Whether the reader chose the place, as a jump to a chapter the walk
    /// has not reached does. A restore's place is the one already on the
    /// card, so the page it reaches is held like the landing. A chosen place
    /// is a new one, and the page it reaches is where the reader now is.
    chosen: bool,
    /// True after a `JumpChapter` lands short until `last_request` reaches
    /// `hold.landed()`, preventing pre-jump frames from retiring or pausing
    /// this wait before `Loaded` paints.
    awaiting_landing: bool,
    /// True only for an emergency fallback to page 0 after a failed chapter-jump
    /// reload; normal `flush_pending_progress` (e.g. `RefreshCatalog`) must not
    /// retire it on behalf of an older `pending_progress` before `StoreProgress(0)` runs.
    fallback_hold: bool,
    /// An in-flight Type edit owns this place until its final tagged answer.
    /// While it is active the old panel page is not a navigation decision.
    relayout_request_id: Option<u32>,
    /// Target page queued by `PlaceOutcome::Moved(page)` so background build slices
    /// keep its section resident until `display`'s `last_request` advances to `page`.
    resolved_page: Option<u32>,
    /// A scan advanced the catalog epoch and the card refused the lookup that
    /// rebinds this place's book to its new row. A refused read does not show
    /// that the book left, so the wait stays live and an idle slice retries
    /// the rebind before anything dereferences the row.
    rebind_owed: bool,
    /// Set when an in-flight Type relayout is retired/canceled so subsequent
    /// idle image slices never announce the abandoned provisional layout.
    #[cfg(feature = "touch-ui")]
    canceled_relayout: bool,
    /// Global state write deferred until an unreached Type relayout settles on a
    /// readable landing page so a failed deferred load never leaves failed
    /// typography in `STATEA`/`STATEB`.
    #[cfg(feature = "touch-ui")]
    deferred_pointer: Option<PersistedAppState>,
    /// Outgoing `(index, type_settings, portrait, screen)` captured before a
    /// deferred Type relayout stages the new layout so aborting restores it.
    #[cfg(feature = "touch-ui")]
    rollback_layout: Option<(u16, display::font::TypeSettings, bool, u32)>,
}

/// Whether a progress record may replace its book's stored place, ending the
/// hold when it may.
///
/// A restore still owed holds the reader on a page the open picked, so writing
/// that page's anchor over the stored one discards the position the restore
/// exists to reach. The reader turning a page supersedes the restore and is
/// worth storing.
///
/// Ends the hold here rather than in the settle slices, which a stopped hold
/// does not schedule, and before the write is attempted, since the reader
/// chose the page whether or not the card takes it.
pub fn place_may_be_replaced(
    pending_place: &mut Option<PendingPlace>,
    record: &AppStateRecord,
) -> bool {
    retire_superseded_place(pending_place, record);
    !progress_is_held(pending_place, record)
}

fn progress_is_held(pending_place: &Option<PendingPlace>, record: &AppStateRecord) -> bool {
    matches!(
        pending_place
            .as_ref()
            .map(|waiting| waiting.hold.verdict(record.book_id, record.screen)),
        Some(app_core::storage_loop::HoldVerdict::Held)
    )
}

/// Drop a restore's claim once a record proves the reader has gone somewhere
/// they chose, and note a held record that shows the app took a move.
///
/// Called on arrival as well as at the write, because the two are different
/// moments: a record can be coalesced away or refused by the card, and the
/// reader moved either way.
fn retire_superseded_place(pending_place: &mut Option<PendingPlace>, record: &AppStateRecord) {
    let Some(waiting) = pending_place.as_mut() else {
        return;
    };
    match waiting.hold.verdict(record.book_id, record.screen) {
        app_core::storage_loop::HoldVerdict::Superseded => *pending_place = None,
        app_core::storage_loop::HoldVerdict::Held => {
            waiting.hold.saved(record.book_id, record.screen);
        }
        app_core::storage_loop::HoldVerdict::Unrelated => {}
    }
}

/// How many refused reads a waiting place takes before it is let go.
///
/// A bound on a card that is not answering, not on how far a walk may go: the
/// place is durable on the card either way, so the cost of giving up is this
/// session's resume, and the next open asks again.
const PLACE_READ_REFUSALS: u8 = 8;

/// Consecutive background-build read refusals an active TypeRelayout tolerates
/// before failing back to the previous typography.
#[cfg(feature = "touch-ui")]
const RELAYOUT_BUILD_RETRIES: u8 = 4;

/// List the library root again after a scan, and tell the app.
///
/// A scan replaces the catalog, and the rows on screen came off the card it
/// was built from. Nobody pressed anything, so what goes out is unsolicited,
/// naming the catalog it was taken from. A move already in flight against
/// that same catalog keeps the screen, since it can still land; a move
/// against the catalog this scan replaced is overruled, because the reset has
/// already taken the storage task somewhere else and the move can only come
/// back refused.
///
/// A card that answered the scan and then would not answer for the rows is
/// reported as unreadable rather than as an empty library. The two look
/// identical in a row count and are not the same thing: one is a library to
/// add books to, the other is a library that could not be read, and the
/// screen says different things about them.
pub fn relist_library_folder(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    portrait: bool,
) {
    // The pending fallback owns the next listing and its physical anchor.
    // A generic root relist must not replace its epoch or selection before
    // the dedicated background recovery has synchronized the app.
    if sd_library.title_fallback_pending() {
        return;
    }
    let started = Instant::now();
    let listed = card
        .with_root(|root| reader_cache::browse::relist_root(sd_library, root, portrait))
        .ok()
        .flatten();
    // Part of what a boot costs, and the one listing nobody pressed for.
    bench_log!(
        "bench: folder_relist rows={} ok={} ms={} t_ms={}",
        listed.map_or(0, |listing| listing.count),
        listed.is_some(),
        started.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
    let browse_epoch = sd_library.browse_epoch();
    match listed {
        Some(listing) => {
            host.send_required(&LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch,
                depth: listing.depth,
                count: listing.count,
                books: listing.books,
                selection: listing.selection,
            });
            request_stale_catalog_refresh(host, sd_library);
        }
        None => {
            slog!("library: the card would not list the root after a scan");
            // The scan's own verdict stands for the catalog; this one is
            // about whether the library can be shown at all, and it cannot.
            sd_library.status = LibraryScanStatus::Error;
            host.send_required(&LibraryEvent::LibraryUnreadable { browse_epoch });
        }
    }
}

fn request_stale_catalog_refresh(host: &mut impl Host, library: &mut ReaderStore) {
    if library.request_stale_catalog_refresh() {
        host.requeue(StorageCommand::RefreshCatalog);
    }
}

enum StaleLanding {
    Book(
        proto::library_path::BookRoot,
        proto::library_path::LibraryPath,
        u32,
    ),
    Folder(heapless::String<{ proto::library_path::MAX_COMPONENT_BYTES }>),
    Cursor,
}

fn stale_landing(library: &ReaderStore) -> StaleLanding {
    stale_landing_at(library, library.browse().selection())
}

fn stale_landing_at(library: &ReaderStore, selection: u16) -> StaleLanding {
    let Some(row) = library.folder_row(usize::from(selection)) else {
        return StaleLanding::Cursor;
    };
    if row.is_dir {
        StaleLanding::Folder(row.name.clone())
    } else if let Some((at, locator, size)) = reader_cache::browse::row_book(library, selection) {
        StaleLanding::Book(at, locator, size)
    } else {
        StaleLanding::Cursor
    }
}

fn relist_after_stale_refresh(
    card: &mut impl Card,
    host: &mut impl Host,
    library: &mut ReaderStore,
    portrait: bool,
    landing: StaleLanding,
) {
    if library.title_fallback_pending() {
        return;
    }
    library.retire_browse_addresses();
    let hint = match &landing {
        StaleLanding::Book(at, locator, size) => {
            match crate::library_sd::find_index_by_locator(card, *at, locator.as_str(), *size) {
                crate::library_sd::CatalogRow::Found(index) => Some(index),
                _ => None,
            }
        }
        _ => None,
    };
    let listed = card
        .with_root(|root| match &landing {
            StaleLanding::Book(at, locator, size) => hint.and_then(|row| {
                reader_cache::browse::relist_on_book_indexed(
                    library, root, portrait, *at, locator, *size, row,
                )
            }),
            StaleLanding::Folder(name) => {
                reader_cache::browse::relist_on_folder(library, root, portrait, name.as_str())
            }
            StaleLanding::Cursor => reader_cache::browse::list_here(library, root, portrait),
        })
        .ok()
        .flatten();
    if let Some(listing) = listed {
        host.send_required(&LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: library.browse_epoch(),
            depth: listing.depth,
            count: listing.count,
            books: listing.books,
            selection: listing.selection,
        });
        request_stale_catalog_refresh(host, library);
    } else {
        relist_library_folder(card, host, library, portrait);
    }
}

/// Relist the folder browsing is in, unasked, after a rescan shows it still
/// exists, with the cursor on the book at `locator` under `at`, the one the
/// reader picked there.
pub fn relist_library_folder_here(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    portrait: bool,
    place: (
        proto::library_path::BookRoot,
        &proto::library_path::LibraryPath,
        u32,
        u16,
    ),
) {
    if sd_library.title_fallback_pending() {
        return;
    }
    let (at, locator, size, catalog_row) = place;
    let listed = card
        .with_root(|root| {
            reader_cache::browse::relist_on_book_indexed(
                sd_library,
                root,
                portrait,
                at,
                locator,
                size,
                catalog_row,
            )
        })
        .ok()
        .flatten();
    match listed {
        Some(listing) => {
            host.send_required(&LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: sd_library.browse_epoch(),
                depth: listing.depth,
                count: listing.count,
                books: listing.books,
                selection: listing.selection,
            });
            request_stale_catalog_refresh(host, sd_library);
        }
        // The folder would not list, so fall back to the root, which reports
        // its own failure.
        None => relist_library_folder(card, host, sd_library, portrait),
    }
}

/// A book whose spine walk is still running after a progressive open published
/// it early.
///
/// This is not the build's state — that lives in the EPUB scratch, beside the
/// section records it describes, so the two cannot drift. This is only what the
/// loop needs: which book, and when the walk began, for the closing bench line.
#[derive(Clone, Copy)]
pub struct BackgroundBuild {
    book_id: u32,
    started: Instant,
    /// Consecutive steps that never began. Cleared by anything that proves the
    /// card is answering — a step that actually ran, or a foreground open that
    /// carried this walk through — so a hiccup does not go on slowing a build
    /// the card has already come back for.
    attempts: u8,
}

/// Carry the loop's background-build handle across one open or extend.
///
/// The distinction that matters is `Carried`: a page turn crossing a section
/// boundary arrives as an extend and is answered from the cache, which must
/// not be read as "the build ended". Only the reader-cache layer can tell the
/// difference — it knows whether the fast path answered — so this just follows
/// its verdict.
pub fn apply_build_outcome(
    background_build: &mut Option<BackgroundBuild>,
    outcome: book_build::BookBuildOutcome,
    book_id: u32,
) {
    match outcome {
        book_build::BookBuildOutcome::Settled => *background_build = None,
        book_build::BookBuildOutcome::Started => {
            *background_build = Some(BackgroundBuild {
                book_id,
                started: Instant::now(),
                attempts: 0,
            })
        }
        // The handle is normally already there, and what it needs is its retry
        // budget cleared: reaching here means a foreground open just took an SD
        // session, read this book's index and a section out of it, and came back
        // with the walk still valid. That is direct evidence the card is
        // answering again, so a walk sitting out a 30 s backoff should not wait
        // the rest of it — the reader can cross the frontier inside that window.
        //
        // Adopting a *missing* handle is the separate safety net, for anything
        // that drops it without ending the walk — a cache clear for another
        // book, say — so a still-valid build is picked back up rather than
        // stranded half-written. A handle naming another book is stale by the
        // same reasoning, since `Carried` proves the resume belongs to this one.
        book_build::BookBuildOutcome::Carried => match background_build {
            Some(pending) if pending.book_id == book_id => pending.attempts = 0,
            _ => {
                *background_build = Some(BackgroundBuild {
                    book_id,
                    started: Instant::now(),
                    attempts: 0,
                })
            }
        },
    }
}

fn emit_chapters_loaded(
    host: &mut impl Host,
    sd_library: &ReaderStore,
    request_id: u32,
    book_id: u32,
) {
    host.send_loaded(&LibraryEvent::ChaptersLoaded {
        request_id,
        book_id,
        pages: sd_library.advertised_page_count(),
        complete: !sd_library.book_index_is_partial(),
        chapters: sd_library.chapter_count_for_ui(),
        current_chapter: sd_library.current_chapter(),
        chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
        chapter_subsections: reader_cache::store::chapter_subsections_for_event(sd_library),
        layout_stamp: Some(app_core::LayoutStamp::for_settings(
            sd_library.type_settings(),
            sd_library.portrait(),
        )),
    });
}

/// The boot's probes of the card that no book depends on for its place: the
/// saved network, so the Wireless screen can offer connect or forget
/// honestly, and the custom font, which has to be known before a page set in
/// it is laid out or matched to its cache.
#[inline(never)]
fn load_network_and_font(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    font_metrics: &mut crate::custom_font::MetricCache,
    pending_settings: &mut Option<PersistedAppState>,
    #[cfg(feature = "touch-ui")] pending_place: &mut Option<PendingPlace>,
) {
    if let Some(record) = book_build::load_wifi_credentials(card) {
        let ssid = app_core::WifiSsid {
            bytes: record.ssid,
            len: record.ssid_len,
        };
        slog!("wifi: saved network '{}'", ssid.as_str());
        host.network_saved(ssid);
    } else {
        slog!("wifi: no saved network");
    }
    rescan_font_packs(
        card,
        host,
        sd_library,
        font_metrics,
        pending_settings,
        #[cfg(feature = "touch-ui")]
        pending_place,
    );
}

/// Serve the catalog snapshot, restore the saved book against it and list
/// the library, or queue the scan that has to come first.
#[inline(never)]
#[cfg_attr(feature = "touch-ui", expect(clippy::too_many_arguments))] // Touch builds add the relayout epoch, place wait, and background build.
fn load_catalog_and_restore(
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    state_restored: &mut StateRestore,
    #[cfg(feature = "touch-ui")] epoch_before: u32,
    #[cfg(feature = "touch-ui")] pending_place: &mut Option<PendingPlace>,
    #[cfg(feature = "touch-ui")] background_build: &mut Option<BackgroundBuild>,
    portrait: bool,
) -> Option<RestoredBook> {
    if !crate::library_sd::load_catalog_cache(card, sd_library) {
        host.requeue(StorageCommand::RefreshCatalog);
        return None;
    }
    #[cfg(feature = "touch-ui")]
    let _ = stop_relayout_after_scan(
        host,
        sd_library,
        epoch_before,
        pending_place,
        background_build,
        false,
    );
    // Restored goes out first so the very next Home repaint already shows the
    // saved book; the Scanned default then sees an SD book active and leaves
    // it alone.
    let restored = restore_book(card, host, sd_library, state_restored, false);
    // Restoring a missing or replaced active book already queued the same
    // catalog refresh that stale membership would ask for. Do not enqueue a
    // second scan behind it.
    if *state_restored == StateRestore::AfterScan {
        sd_library.mark_stale_catalog_refresh_requested();
    }
    host.send(&LibraryEvent::Scanned {
        count: sd_library.catalog_count_u16(),
        catalog_epoch: sd_library.catalog_epoch(),
    });
    relist_library_folder(card, host, sd_library, portrait);
    restored
}

/// Load the restored book's saved page from its cache, at the layout the app
/// will open it with. `None` leaves the open to do all of it, which is what a
/// missing or unfinished cache needs.
#[inline(never)]
fn preload_page(
    card: &mut impl Card,
    library: &mut ReaderStore,
    fonts: &mut crate::custom_font::MetricCache,
    book: &RestoredBook,
) -> Option<PreloadedPage> {
    let index = usize::from(book.index);
    let place = book_build::load_place(card, library, index);
    let (chapter, page) = match place {
        Some(book_build::SavedPlace::Unreadable) => return None,
        Some(place @ book_build::SavedPlace::Page { .. }) => place.provisional(),
        // The page the restore counted is the place's own unless the layout
        // changed since, and it saves reading the wrong section first.
        Some(place) => (place.provisional().0, book.page),
        None => (0, book.page),
    };
    book_build::adopt_layout(card, library, fonts, book.type_settings, book.portrait);
    if !book_build::load_cached_page(card, library, index, chapter, page) {
        slog!("restore: page {} not preloaded; no complete cache", page);
        return None;
    }
    let target = match place {
        Some(place) => book_build::resolve_place(card, library, index, place),
        None => book_build::PlaceTarget::Keep,
    };
    let landing = match target {
        book_build::PlaceTarget::Page(landing) => landing,
        book_build::PlaceTarget::Keep => page,
        // The open settles these with the store as a boot leaves it.
        book_build::PlaceTarget::Extend(_) | book_build::PlaceTarget::Unavailable => {
            book_build::forget_loaded_page(library);
            return None;
        }
    };
    if !library.covers_global_page(index, landing)
        && !book_build::load_cached_page(card, library, index, chapter, landing)
    {
        return None;
    }
    slog!("restore: page {} preloaded", landing);
    let font_pack_identity = if book.type_settings.family == display::font::FontFamily::Custom {
        library.font_pack_identity(book.type_settings.pack)
    } else {
        0
    };
    library
        .covers_global_page(index, landing)
        .then_some(PreloadedPage {
            index: book.index,
            catalog_epoch: library.catalog_epoch(),
            font_list: library.font_list(),
            font_pack_identity,
            place,
            target,
            page: landing,
        })
}

/// Apply one admitted storage command, updating the store and reporting
/// outcomes through `host`. `portrait` selects the folder listing's layout.
/// A stale pick whose progress flush succeeds is announced and retained in
/// `pending_rescan` for the caller to finish after painting its progress plate.
///
/// Kept out of line so the task loop's poll frame stays small; the storage
/// arms below carry multi-KB scratch and run near the stack floor.
#[inline(never)]
#[expect(clippy::too_many_arguments)] // Storage command dispatch receives each task-owned state field directly.
pub fn handle_storage_command(
    mut command: StorageCommand,
    card: &mut impl Card,
    host: &mut impl Host,
    sd_library: &mut ReaderStore,
    font_metrics: &mut crate::custom_font::MetricCache,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
    sync_session: &mut SyncSession,
    pending_progress: &mut Option<AppStateRecord>,
    pending_progress_global_only: &mut bool,
    pending_settings: &mut Option<PersistedAppState>,
    last_progress_write: &mut Option<Instant>,
    state_restored: &mut StateRestore,
    background_build: &mut Option<BackgroundBuild>,
    pending_place: &mut Option<PendingPlace>,
    catalog_refresh: &mut CatalogRefresh,
    reading_reload_owed: &mut ReadingReload,
    portrait: bool,
    pending_rescan: &mut Option<PendingRescan>,
    frontlight: &mut FrontlightPersist,
    preloaded: &mut Option<PreloadedPage>,
) {
    // The session decides what may run: progress writes stay alive during a
    // sync session (they are cheap and harmless); everything
    // that touches the EPUB scratch is gone until the session's reset.
    if !sync_session.admits(&command) {
        slog!("storage: refused during sync session");
        // A command the app is waiting on gets its refusal, not silence. The
        // reader can leave the Wireless screen while a join still holds the
        // loan, and an open or a Library move dropped here held the input
        // gate, or the Library rail, until the session's reset.
        match command {
            // Only the open still being waited on: a failed open rolls back
            // whichever open is current.
            StorageCommand::OpenBook {
                request_id,
                book_id,
                ..
            }
            | StorageCommand::JumpChapter {
                request_id,
                book_id,
                ..
            } if request_id == host.latest_reader_request_id() => {
                host.send_required(&LibraryEvent::BookOpenFailed {
                    book_id,
                    catalog_mismatch: false,
                    catalog_epoch: None,
                    request_tag: app_core::loaded_request_tag(request_id),
                });
            }
            StorageCommand::ChooseLibraryRow { request_id, .. }
            | StorageCommand::LeaveLibraryFolder { request_id, .. }
            | StorageCommand::AdoptTitleIndex { request_id, .. }
            | StorageCommand::ShowBookFolder { request_id } => {
                host.send_required(&LibraryEvent::RowFailed { request_id });
            }
            StorageCommand::ClearBookCache { request_id, .. } => {
                host.send(&LibraryEvent::CacheCleared {
                    request_id,
                    ok: false,
                });
            }
            StorageCommand::LoadChapters {
                request_id,
                book_id,
                ..
            } if request_id == host.latest_reader_request_id() => {
                emit_chapters_loaded(host, sd_library, request_id, book_id);
            }
            _ => {}
        }
        return;
    }
    match command {
        StorageCommand::AdoptTitleIndex { request_id, .. } => {
            // Adoption needs the pending job held by StorageTask::handle.
            host.send_required(&LibraryEvent::RowFailed { request_id });
        }
        StorageCommand::LoanSyncMemory => {
            // The background handle is deliberately *not* dropped here. A loan
            // that gets refused below returns with the scratch — and the walk's
            // section records in it — completely intact, and dropping the only
            // thing that schedules that walk would strand it: the loop's branch
            // is gated on the handle, and a reader already at the frontier
            // cannot issue the extend that would re-adopt it. It is cleared
            // once the scratch is actually gone.
            //
            // The session only ends in a reset, so any coalesced position
            // must reach the card before the scratch is dismantled.
            if !flush_pending_progress_with_mode(
                card,
                sd_library,
                pending_progress,
                pending_progress_global_only,
                last_progress_write,
                pending_place,
            ) || !flush_pending_settings(card, sd_library, pending_settings)
                || !frontlight.flush(card)
            {
                // The wifi task is blocked on this answer; a silent return
                // would strand it (and the Wireless screen) forever. Refuse
                // observably so it can report the failure and re-park.
                slog!("storage: sync loan refused; progress persistence failed");
                host.refuse_sync_loan();
                return;
            }
            host.ensure_scratch(epub_scratch);
            let Some(scratch) = epub_scratch.take() else {
                host.refuse_sync_loan();
                return;
            };
            // The scratch is out of the reader's hands now, taking the walk's
            // section records with it. Past this point the loan is granted and
            // the session ends in a reset, so there is nothing left to schedule.
            *background_build = None;
            sync_session.loan_granted();
            host.grant_sync_loan(card, scratch);
        }
        StorageCommand::LoadCatalogCache => {
            // One card session on a boot, where the reader waits for each.
            // Retiring a relayout can rebuild a book, too deep for the
            // session's stack, and a refused frontlight write can leave its
            // block in the session's cache. Neither is owed on a boot.
            let apart = frontlight.pending.is_some()
                || pending_place
                    .as_ref()
                    .is_some_and(|waiting| waiting.relayout_request_id.is_some());
            #[cfg(feature = "touch-ui")]
            let epoch_before = sd_library.catalog_epoch();
            in_one_session(card, |card| {
                load_network_and_font(
                    card,
                    host,
                    sd_library,
                    font_metrics,
                    pending_settings,
                    #[cfg(feature = "touch-ui")]
                    pending_place,
                );
                if !apart {
                    restore_or_flush_frontlight(card, host, frontlight);
                    let _ = load_catalog_and_restore(
                        card,
                        host,
                        sd_library,
                        state_restored,
                        #[cfg(feature = "touch-ui")]
                        epoch_before,
                        #[cfg(feature = "touch-ui")]
                        pending_place,
                        #[cfg(feature = "touch-ui")]
                        background_build,
                        portrait,
                    );
                }
            });
            if apart {
                // Retire an active Custom TypeRelayout as soon as Custom disappears,
                // even if the subsequent flush fails before scanning the catalog, so a
                // later build slice cannot finish as Custom under Literata state.
                #[cfg(feature = "touch-ui")]
                retire_relayout_after_scan(
                    card,
                    host,
                    sd_library,
                    font_metrics,
                    epoch_before,
                    pending_place,
                    background_build,
                    epub_scratch,
                );
                restore_or_flush_frontlight(card, host, frontlight);
                in_one_session(card, |card| {
                    let _ = load_catalog_and_restore(
                        card,
                        host,
                        sd_library,
                        state_restored,
                        #[cfg(feature = "touch-ui")]
                        epoch_before,
                        #[cfg(feature = "touch-ui")]
                        pending_place,
                        #[cfg(feature = "touch-ui")]
                        background_build,
                        portrait,
                    );
                });
            }
        }
        StorageCommand::RefreshCatalog => {
            let stale_landing = sd_library
                .stale_catalog_refresh_requested()
                .then(|| stale_landing(sd_library));
            restore_or_flush_frontlight(card, host, frontlight);
            // Before the packs are listed again: the owed page number means
            // something only in the pack it was counted in. A refused write
            // leaves the old list standing until the retry. A record that
            // owes no place does not wait for its write.
            let saved = flush_pending_progress_with_mode(
                card,
                sd_library,
                pending_progress,
                pending_progress_global_only,
                last_progress_write,
                pending_place,
            );
            if !saved && !*pending_progress_global_only {
                slog!("sd: the reading position would not save; not listing over it");
                catalog_refresh.refuse();
                return;
            }
            *preloaded = None;
            rescan_font_packs(
                card,
                host,
                sd_library,
                font_metrics,
                pending_settings,
                #[cfg(feature = "touch-ui")]
                pending_place,
            );
            #[cfg(feature = "touch-ui")]
            let epoch_before = sd_library.catalog_epoch();
            // Retire an active Custom TypeRelayout as soon as Custom disappears,
            // even if the subsequent flush fails before scanning the catalog, so a
            // later build slice cannot finish as Custom under Literata state.
            #[cfg(feature = "touch-ui")]
            retire_relayout_after_scan(
                card,
                host,
                sd_library,
                font_metrics,
                epoch_before,
                pending_place,
                background_build,
                epub_scratch,
            );
            let arena = book_build::CatalogArenaState::capture(sd_library);
            let Some(scan) = scan_books_after_flush(
                card,
                sd_library,
                pending_progress,
                pending_progress_global_only,
                last_progress_write,
                pending_place,
                catalog_refresh,
            ) else {
                catalog_refresh.refuse();
                return;
            };
            // Restore the TOC window or reading section before any app or
            // synthetic shell render can read it. Even a fast scan borrows the
            // text arena. Preserve any outstanding obligation when no arena
            // was captured (for instance, a refresh while already empty).
            if let Some(arena) = arena {
                let walk_is_live = book_build::build_walk_is_live(
                    sd_library,
                    background_build.map(|pending| pending.book_id),
                    epub_scratch.as_deref(),
                );
                *reading_reload_owed = if arena.restore(card, sd_library, walk_is_live) {
                    ReadingReload::None
                } else {
                    ReadingReload::Owed {
                        rebind_allowed: scan.reader_lookup_refused == Some(true),
                    }
                };
            } else if let Some(refused) = scan.reader_lookup_refused {
                if let ReadingReload::Owed { rebind_allowed } = reading_reload_owed {
                    *rebind_allowed = refused;
                }
            }
            // Past the write, this is an ordinary refresh whatever its scan
            // did, so the refused writes' backoff is spent.
            *catalog_refresh = CatalogRefresh::default();
            restore_saved_state(card, host, sd_library, state_restored, false);
            host.send(&LibraryEvent::Scanned {
                count: sd_library.catalog_count_u16(),
                catalog_epoch: sd_library.catalog_epoch(),
            });
            scan.send_retired_wait(host);
            #[cfg(feature = "touch-ui")]
            retire_relayout_after_scan(
                card,
                host,
                sd_library,
                font_metrics,
                epoch_before,
                pending_place,
                background_build,
                epub_scratch,
            );
            if let Some(landing) = stale_landing {
                relist_after_stale_refresh(card, host, sd_library, portrait, landing);
            } else {
                relist_library_folder(card, host, sd_library, portrait);
            }
        }
        StorageCommand::OpenBook {
            request_id,
            book_id,
            index,
            ..
        }
        | StorageCommand::ExtendSection {
            request_id,
            book_id,
            index,
            ..
        } => {
            let storage_start = Instant::now();
            let latest_request_id = host.latest_reader_request_id();
            settle_open_typeface(sd_library, &mut command);
            // The transaction's order lives in `OpenSequence` so a host test can
            // drive it against a card model that fails whichever write it likes;
            // this arm supplies a real card and reports back what it did.
            let Some(mut open) =
                OpenSequence::begin(&command, latest_request_id, sd_library.catalog_epoch())
            else {
                bench_log!(
                    "storage: stale open skipped request={} latest={} book_id={} index={}",
                    request_id,
                    latest_request_id,
                    book_id,
                    index
                );
                return;
            };
            if open.is_extend()
                && sd_library.layout_pack_lost()
                && open.type_settings() == sd_library.type_settings()
            {
                // The page asked for was counted in a pack that has left its
                // place. The app has yet to hear, and then opens the book
                // again at the saved place.
                slog!("storage: extend skipped; its font pack left its place");
                return;
            }
            // Only the first open after the boot can be the one it is for.
            let preloaded = preloaded
                .take()
                .filter(|page| page.answers(&command, sd_library));
            // A Library pick crosses the app queue before returning as this
            // open. The catalog epoch fences the row; check the exact live
            // place and size again before a cache hit can bypass the EPUB.
            // Gate on matching catalog_epoch so a card read refusal cannot mask
            // an already-detected epoch mismatch. The boot checked the file
            // of a preloaded page.
            if preloaded.is_none()
                && matches!(
                    command,
                    StorageCommand::OpenBook {
                        catalog_epoch: Some(named),
                        ..
                    } if named == sd_library.catalog_epoch()
                )
            {
                match crate::library_sd::live_catalog_book(card, index) {
                    crate::library_sd::LiveBook::Present => {}
                    crate::library_sd::LiveBook::Missing => {
                        host.send_required(&LibraryEvent::BookOpenFailed {
                            book_id,
                            catalog_mismatch: true,
                            catalog_epoch: Some(sd_library.catalog_epoch()),
                            request_tag: app_core::loaded_request_tag(request_id),
                        });
                        return;
                    }
                    crate::library_sd::LiveBook::Unreadable => {
                        host.send_required(&LibraryEvent::BookOpenFailed {
                            book_id,
                            catalog_mismatch: false,
                            catalog_epoch: None,
                            request_tag: app_core::loaded_request_tag(request_id),
                        });
                        return;
                    }
                }
            }
            #[cfg(feature = "touch-ui")]
            if let StorageCommand::OpenBook {
                catalog_epoch,
                type_settings,
                previous: Some(prev),
                resolve_place: true,
                ..
            } = command
            {
                if prev.book_id == book_id
                    && catalog_epoch.is_none_or(|named| named == sd_library.catalog_epoch())
                    && type_settings.family == display::font::FontFamily::Custom
                    && type_settings.pack >= sd_library.font_pack_count()
                {
                    host.send_required(&LibraryEvent::BookOpenFailed {
                        book_id,
                        catalog_mismatch: false,
                        catalog_epoch: None,
                        request_tag: app_core::loaded_request_tag(request_id),
                    });
                    return;
                }
            }
            #[cfg(feature = "touch-ui")]
            let mut relayout_rollback_layout: Option<(
                u16,
                display::font::TypeSettings,
                bool,
                u32,
            )> = None;
            // Keep OpenSequence's app handle unchanged. Its card-facing actions
            // use the physical row resolved at StageBook, after close-out.
            let mut row = index;
            let row_open = matches!(
                command,
                StorageCommand::OpenBook {
                    catalog_epoch: Some(_),
                    ..
                }
            );
            // `Some(ram_hit)` once a section load was reached; a transaction the
            // close-out refused never gets that far and must not report an open
            // that did not happen.
            let mut section_loaded = None;
            // Set by a section load that left nothing readable, and read by
            // the announcement, which must then say so rather than report the
            // counts of an empty store.
            let mut landed_nothing = false;
            // Read at the saved-position step and spent at the section load,
            // which is where a place first has a pagination to resolve in.
            let mut opening_place: Option<book_build::SavedPlace> = None;
            let exact_return = matches!(
                command,
                StorageCommand::OpenBook {
                    previous: None,
                    pointer: None,
                    resolve_place: false,
                    resume_at_start,
                    chapter,
                    target_pages,
                    ..
                } if !(resume_at_start && chapter == 0 && target_pages == 0)
            );
            loop {
                match open.next() {
                    OpenAction::CloseOutDeparting(mut previous) => {
                        settle_typeface(sd_library, &mut previous);
                        sd_library.set_image_mode(previous.image_mode);
                        let stored = close_out_departing_book_with_mode(
                            card,
                            sd_library,
                            pending_progress,
                            pending_progress_global_only,
                            last_progress_write,
                            pending_place,
                            previous,
                        );
                        if !stored {
                            slog!(
                                "storage: book open {:?} book_id={} departing={}",
                                book_open_outcome(false, false),
                                book_id,
                                previous.book_id,
                            );
                        }
                        open.departing_stored(stored);
                    }
                    OpenAction::FlushPending => {
                        let flushed =
                            flush_pending_progress_with_mode(
                                card,
                                sd_library,
                                pending_progress,
                                pending_progress_global_only,
                                last_progress_write,
                                pending_place,
                            ) && flush_pending_settings(card, sd_library, pending_settings);
                        if !flushed {
                            slog!(
                                "storage: book open {:?} book_id={} pending_flush_failed",
                                book_open_outcome(false, false),
                                book_id,
                            );
                        }
                        open.departing_stored(flushed);
                    }
                    OpenAction::Refuse {
                        book_id,
                        catalog_mismatch,
                    } => {
                        // Nothing has been opened, so the reader is still whole
                        // on the book it was reading. Announcing the new one
                        // would strand that page: the app has already left the
                        // book that owns it and will never reissue it.
                        host.send_required(&LibraryEvent::BookOpenFailed {
                            book_id,
                            catalog_mismatch,
                            catalog_epoch: catalog_mismatch.then(|| sd_library.catalog_epoch()),
                            request_tag: app_core::loaded_request_tag(request_id),
                        });
                        open.refused();
                    }
                    OpenAction::StageBook {
                        index,
                        type_settings,
                        portrait,
                    } => {
                        // A place belongs to the open that read it, so an
                        // open ends whatever an earlier one left waiting. An
                        // extend is that same open asking for more of its
                        // book and inherits it instead: a restore settling on
                        // a page raises one, and ending the place here would
                        // have the restore cancel itself. An overtaken place
                        // is retired in `resolve_pending_place`, where the
                        // reader's own move can be told apart. A fenced exact
                        // return also continues the same session; validate its
                        // hold below once the current catalog entry is staged.
                        if !open.is_extend() && !exact_return {
                            *pending_place = None;
                        }
                        // Read this book's catalog record into the active-entry
                        // slot so the reader pipeline (load_position,
                        // build_or_load) resolves it from the card rather than
                        // the list window. An unfenced open names a reader
                        // handle, not a row; resolve it only after close-out.
                        let resolved = if row_open {
                            if crate::library_sd::load_active_entry(
                                card,
                                sd_library,
                                index as usize,
                            ) {
                                sd_library.bind_reader_handle(index as usize, index as usize);
                                Ok(index as usize)
                            } else {
                                // The fenced pick already proved the live file.
                                Err(ReaderFault::Card)
                            }
                        } else {
                            crate::library_sd::load_reader_entry_checked(
                                card,
                                sd_library,
                                index as usize,
                            )
                        };
                        // Adopt the command's type settings before the RAM fast
                        // path: a settings change drops the loaded page
                        // coverage, so the request falls through to the cache
                        // load/rebuild below.
                        #[cfg(feature = "touch-ui")]
                        if let StorageCommand::OpenBook {
                            previous: Some(prev),
                            ..
                        } = command
                        {
                            if let Ok(resolved_row) = resolved {
                                if prev.book_id == book_id
                                    && sd_library.loaded_reader_row(book_id) == Some(resolved_row)
                                    && sd_library.reader_status() == BookLoadStatus::Ready
                                {
                                    relayout_rollback_layout = Some((
                                        resolved_row as u16,
                                        sd_library.type_settings(),
                                        sd_library.portrait(),
                                        prev.screen,
                                    ));
                                }
                            }
                        }
                        // Adopt the requested layout even when resolution fails,
                        // so the matching reader error replaces the loading plate.
                        // On success this also invalidates old page coverage
                        // before the RAM fast path.
                        book_build::adopt_layout(
                            card,
                            sd_library,
                            font_metrics,
                            type_settings,
                            portrait,
                        );
                        let resolved = match resolved {
                            Ok(row) => row,
                            Err(fault) => {
                                if row_open && !exact_return {
                                    sd_library.row_staging_failed(index as usize);
                                } else {
                                    sd_library.reader_resolution_failed(index as usize);
                                }
                                sd_library.set_reader_fault(fault);
                                landed_nothing = true;
                                open.section_failed();
                                continue;
                            }
                        };
                        row = resolved as u16;
                        if !row_open && (exact_return || open.is_extend()) {
                            rebind_pending_place_row(sd_library, pending_place, book_id, resolved);
                        }
                        if (exact_return || open.is_extend())
                            && pending_place.as_ref().is_some_and(|waiting| {
                                waiting.index != row
                                    || waiting.source_identity
                                        != source_identity(sd_library, book_id)
                                    || waiting.hold.verdict(book_id, u32::from(open.target_page()))
                                        != app_core::storage_loop::HoldVerdict::Held
                            })
                        {
                            *pending_place = None;
                        }
                        open.staged();
                    }
                    OpenAction::LoadSavedPosition { .. } => {
                        let index = row;
                        // The place is read here and resolved after the load:
                        // it names content, and which page that content falls
                        // on is decided by the pagination this open is about
                        // to build.
                        if let Some(page) = preloaded {
                            opening_place = page.place;
                            open.saved_position(
                                opening_place.map(|place| (place.provisional().0, page.page)),
                            );
                        } else {
                            opening_place =
                                book_build::load_place(card, sd_library, index as usize);
                            // If unreadable, keep the incoming position and retry
                            // resolution after loading the section.
                            open.saved_position(opening_place.and_then(|place| match place {
                                book_build::SavedPlace::Unreadable => None,
                                place => Some(place.provisional()),
                            }));
                        }
                        if open.resumed() {
                            slog!(
                                "storage: resume book {} at chapter {} screen {}",
                                book_id,
                                open.target_chapter(),
                                open.target_page()
                            );
                        }
                    }
                    OpenAction::LoadSection { chapter, page, .. } => {
                        *reading_reload_owed = ReadingReload::None;
                        let index = row;
                        // The requested page is usually inside the section
                        // window that is already loaded; answering from RAM
                        // keeps ordinary page turns free of card init, FAT, and
                        // cache-file traffic.
                        let ram_hit = sd_library.loaded_reader_row(book_id) == Some(index as usize)
                            && sd_library.covers_global_page(index as usize, page as u32);
                        section_loaded = Some(ram_hit);
                        if ram_hit {
                            bench_log!(
                                "storage: open hit in RAM request={} book_id={} page={}",
                                request_id,
                                book_id,
                                page
                            );
                        } else {
                            slog!(
                                "storage: open command request={} book_id={} index={} chapter={} target={}",
                                request_id,
                                book_id,
                                index,
                                chapter,
                                page
                            );
                            sd_library.set_reader_status(BookLoadStatus::Loading);
                            let scratch = host.ensure_scratch(epub_scratch);
                            // The transaction around this call is untouched by
                            // a progressive publish: it moves positions, and
                            // this book's position is real whether or not its
                            // tail is indexed yet.
                            let outcome = book_build::build_or_load_book_cache(
                                card,
                                sd_library,
                                index as usize,
                                chapter,
                                page as usize,
                                scratch,
                                font_metrics,
                            );
                            apply_build_outcome(background_build, outcome, book_id);
                            // The store's own answer, not the build's: a build
                            // can report it did what it could and leave the
                            // page short of resident, and a failed one leaves
                            // the store cleared. The announcement reads a
                            // cleared store as a one-page book and clamps the
                            // reader into it, so weaken the position the way a
                            // place does. The build has had its turn at this
                            // page, so the ladder starts below it.
                            if !sd_library.covers_global_page(index as usize, page as u32) {
                                // A page past the end is a position kept from
                                // a longer pagination: the book's last page is
                                // the nearest one to it. If that section will
                                // not load either, or the requested page was
                                // already inside the book, fall back to page 0.
                                let pages = sd_library.advertised_page_count();
                                let first_fallback = if page as u32 >= pages && pages > 0 {
                                    pages - 1
                                } else {
                                    0
                                };
                                let mut landed_fallback = None;
                                for candidate in [first_fallback, 0] {
                                    if candidate == page as u32 {
                                        continue;
                                    }
                                    if load_target_page(
                                        card,
                                        host,
                                        sd_library,
                                        index,
                                        candidate,
                                        book_id,
                                        epub_scratch,
                                        font_metrics,
                                        background_build,
                                    ) {
                                        landed_fallback = Some(candidate);
                                        break;
                                    }
                                    if candidate == 0 {
                                        break;
                                    }
                                }
                                if let Some(fallback) = landed_fallback {
                                    slog!(
                                        "open: page {} would not load; falling back to page {}",
                                        page,
                                        fallback
                                    );
                                    open.resolve_place(fallback);
                                } else {
                                    slog!("open: no page of this book would load");
                                    landed_nothing = true;
                                }
                            }
                        }
                        // The index now describes this book under this
                        // layout, which is the first moment a stored place
                        // can be turned into a page. Once, here: a place
                        // beyond the frontier needs the walk to come to it,
                        // and the walk runs in slices so page turns keep
                        // working while it does.
                        if let Some(place) = opening_place.take() {
                            let resolved = match preloaded {
                                Some(page) => page.target,
                                None => book_build::resolve_place(
                                    card,
                                    sd_library,
                                    index as usize,
                                    place,
                                ),
                            };
                            let landing = u32::from(open.target_page());
                            // Where the open actually leaves the reader. The
                            // ladder below can settle somewhere other than the
                            // landing, and the hold has to stand on the page
                            // they are on: one standing anywhere else reads as
                            // the reader having moved, which retires the place
                            // and frees the save it exists to hold back.
                            let mut settled = landing;
                            // Whether the open put the reader on the place's
                            // own page, which ends the asking but not the hold.
                            let mut reached = false;
                            let landed_on = match resolved {
                                book_build::PlaceTarget::Page(target) => {
                                    let loaded = load_target_page(
                                        card,
                                        host,
                                        sd_library,
                                        index,
                                        target,
                                        book_id,
                                        epub_scratch,
                                        font_metrics,
                                        background_build,
                                    );
                                    if loaded {
                                        landed_nothing = false;
                                        section_loaded = Some(preloaded.is_some());
                                        open.resolve_place(target);
                                        settled = target;
                                        reached = true;
                                        Some(())
                                    } else {
                                        // The page is the reader's and its
                                        // text would not come off the card.
                                        // Telling the app they are there
                                        // would put them on a page nothing
                                        // has loaded, so the open lands where
                                        // it is and the place waits.
                                        //
                                        // The attempt cleared the store on
                                        // its way in, so the page this open
                                        // was landing on has to be fetched
                                        // back before the open announces it.
                                        slog!(
                                            "restore: the place resolved and its section \
                                             would not load"
                                        );
                                        section_loaded = Some(false);
                                        // A place that cannot be restored is a
                                        // worse position, not a different
                                        // book. The reader asked for this one,
                                        // so the position weakens and the book
                                        // stays.
                                        match settle_on_a_readable_page(
                                            card,
                                            host,
                                            sd_library,
                                            index,
                                            landing,
                                            book_id,
                                            epub_scratch,
                                            font_metrics,
                                            background_build,
                                        ) {
                                            Some(page) => {
                                                landed_nothing = false;
                                                settled = page;
                                                open.resolve_place(page);
                                            }
                                            None => landed_nothing = true,
                                        }
                                        Some(())
                                    }
                                }
                                // The pagination holding it does not exist
                                // yet, or the card refused to say. Either
                                // way the reader gets the book now and the
                                // place waits for a later slice.
                                book_build::PlaceTarget::Extend(_)
                                | book_build::PlaceTarget::Unavailable => Some(()),
                                book_build::PlaceTarget::Keep => None,
                            };
                            // An open that read nothing is over, and the app
                            // rolls back off this book. A place left waiting
                            // would resolve later and send a `Loaded` for a
                            // transaction that ended, which the open
                            // bookkeeping matches by book alone: it would
                            // answer whichever open of this book is current by
                            // then and take its rollback with it. The place is
                            // on the card, so the next open reads it again.
                            let landed_on = if landed_nothing { None } else { landed_on };
                            *pending_place = landed_on.map(|()| PendingPlace {
                                hold: app_core::storage_loop::PlaceHold::new(book_id, settled),
                                index,
                                source_identity: source_identity(sd_library, book_id),
                                place,
                                refusals: 0,
                                stopped: reached,
                                paused_away: false,
                                chosen: false,
                                awaiting_landing: false,
                                fallback_hold: false,
                                relayout_request_id: host
                                    .active_type_relayout_request_id()
                                    .filter(|&active| active == request_id && !reached),
                                resolved_page: None,
                                rebind_owed: false,
                                #[cfg(feature = "touch-ui")]
                                canceled_relayout: false,
                                #[cfg(feature = "touch-ui")]
                                deferred_pointer: None,
                                #[cfg(feature = "touch-ui")]
                                rollback_layout: relayout_rollback_layout.filter(|_| {
                                    host.active_type_relayout_request_id()
                                        .is_some_and(|active| active == request_id && !reached)
                                }),
                            });
                        }
                        if exact_return || open.is_extend() {
                            if let Some(waiting) = pending_place.as_mut() {
                                if landed_nothing {
                                    // No page was recovered. Keep the persistence
                                    // guard but do not send a later move into the
                                    // unreadable session.
                                    waiting.stopped = true;
                                    waiting.paused_away = false;
                                } else if open.target_page() != page {
                                    // The load's fallback is not a reader choice.
                                    waiting.hold.settled_on(u32::from(open.target_page()));
                                    waiting.stopped = true;
                                    waiting.paused_away = false;
                                } else if waiting.paused_away {
                                    // Resume only a wait paused by leaving Reading,
                                    // retaining its original identity and retry count.
                                    waiting.stopped = false;
                                    waiting.paused_away = false;
                                }
                            }
                        }
                        if landed_nothing {
                            open.section_failed();
                        } else {
                            open.section_loaded();
                        }
                    }
                    OpenAction::StorePointer(state) => {
                        #[cfg(feature = "touch-ui")]
                        if let Some(waiting) = pending_place.as_mut().filter(|waiting| {
                            !waiting.stopped && waiting.relayout_request_id == Some(request_id)
                        }) {
                            waiting.deferred_pointer = Some(state);
                            open.pointer_stored(true);
                            continue;
                        }
                        sd_library.set_image_mode(state.image_mode);
                        let record = record_for_persisted(sd_library, state);
                        let stored = book_build::store_global_state(card, record);
                        // The complete pointer supersedes any older settings, even
                        // when the write is deferred to pending_progress.
                        *pending_settings = None;
                        if stored {
                            *pending_progress = None;
                            *pending_progress_global_only = false;
                            *last_progress_write = Some(Instant::now());
                        } else {
                            // Left owed rather than retried here: the book is
                            // open and the reader is in it, so the only cost of
                            // waiting for the next flush is a reboot in that
                            // window landing back on the old book.
                            *pending_progress = Some(record);
                            #[cfg(feature = "touch-ui")]
                            {
                                *pending_progress_global_only = host
                                    .active_type_relayout_request_id()
                                    .is_some_and(|active| active == request_id);
                            }
                        }
                        let outcome = book_open_outcome(true, stored);
                        debug_assert!(outcome.book_changed());
                        slog!(
                            "storage: book open {:?} book_id={} page={}",
                            outcome,
                            record.book_id,
                            record.screen,
                        );
                        bench_log!(
                            "bench: store_global_state ok={} book_id={} page={} t_ms={}",
                            stored,
                            record.book_id,
                            record.screen,
                            Instant::now().as_millis(),
                        );
                        open.pointer_stored(stored);
                    }
                    OpenAction::Announce { book_id, position } => {
                        // The one thing only this task knows: whether the load
                        // put different text under the reader. `None` means no
                        // section load was reached at all (a refused
                        // transaction), which is not a RAM hit; only a
                        // confirmed one read nothing from the card.
                        //
                        // Sent unconditionally. The app clamps navigation
                        // against the counts in here and clears its open lock
                        // on the event itself, so withholding it is never a
                        // saved refresh — it decides the repaint for itself in
                        // `loaded_repaints`.
                        // Notify the app that the book could not be read,
                        // avoiding invalid page clamp and save operations.
                        if landed_nothing {
                            host.send_required(&LibraryEvent::BookOpenUnreadable {
                                book_id,
                                request_tag: app_core::loaded_request_tag(request_id),
                            });
                            open.announced();
                            continue;
                        }
                        // The page's images, before it is shown, so it never
                        // shows a placeholder a picture would later replace.
                        // A press, or a newer request, abandons the wait:
                        // the page is announced as it is, and the window
                        // pass fills it in behind the press.
                        let shown = position.unwrap_or(u32::from(open.target_page()));
                        page_images_ready(
                            card,
                            host,
                            sd_library,
                            epub_scratch,
                            row as usize,
                            shown,
                            request_id,
                        );
                        let text_replaced =
                            preloaded.is_some() || !matches!(section_loaded, Some(true));
                        host.send_loaded(&LibraryEvent::Loaded {
                            book_id,
                            pages: sd_library.advertised_page_count(),
                            complete: !sd_library.book_index_is_partial(),
                            chapters: sd_library.chapter_count_for_ui(),
                            current_chapter: sd_library.current_chapter(),
                            chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
                            chapter_subsections: reader_cache::store::chapter_subsections_for_event(
                                sd_library,
                            ),
                            position,
                            text_replaced,
                            request_tag: app_core::loaded_request_tag(request_id),
                            layout_stamp: Some(app_core::LayoutStamp::for_settings(
                                sd_library.type_settings(),
                                sd_library.portrait(),
                            )),
                            #[cfg(feature = "touch-ui")]
                            place_pending: pending_place_active(pending_place, book_id),
                            #[cfg(feature = "touch-ui")]
                            jump_landing: app_core::JumpLanding::Chosen,
                        });
                        open.announced();
                    }
                    OpenAction::Done => break,
                }
            }
            if sd_library.title_reland_owed() {
                let index = row;
                let place = sd_library
                    .book_location(index as usize)
                    .and_then(|(at, path)| {
                        proto::library_path::LibraryPath::parse(path)
                            .ok()
                            .and_then(|path| {
                                sd_library
                                    .catalog_entry(index as usize)
                                    .map(|entry| (at, path, entry.byte_size))
                            })
                    });
                let listed = place.and_then(|(at, locator, size)| {
                    card.with_root(|root| {
                        reader_cache::browse::relist_on_book_indexed(
                            sd_library, root, portrait, at, &locator, size, index,
                        )
                    })
                    .ok()
                    .flatten()
                });
                sd_library.finish_title_reland();
                if let Some(listing) = listed {
                    host.send_required(&LibraryEvent::FolderListed {
                        request_id: None,
                        browse_epoch: sd_library.browse_epoch(),
                        depth: listing.depth,
                        count: listing.count,
                        books: listing.books,
                        selection: listing.selection,
                    });
                    request_stale_catalog_refresh(host, sd_library);
                } else {
                    relist_library_folder(card, host, sd_library, portrait);
                }
            }
            if let Some(ram_hit) = section_loaded {
                if !ram_hit {
                    // Also the bench harness's legacy parse of a completed open.
                    slog!(
                        "storage: open complete status={:?} pages={} chapters={}",
                        sd_library.reader_status(),
                        sd_library.advertised_page_count(),
                        sd_library.chapter_count_for_ui()
                    );
                }
                bench_log!(
                    "bench: storage_open request={} book_id={} index={} ram_hit={} elapsed_ms={} status={:?} pages={} chapters={}",
                    request_id,
                    book_id,
                    index,
                    ram_hit,
                    storage_start.elapsed().as_millis(),
                    sd_library.reader_status(),
                    sd_library.advertised_page_count(),
                    sd_library.chapter_count_for_ui(),
                );
            }
        }
        StorageCommand::LoadChapters {
            request_id,
            book_id,
            index,
            catalog_epoch,
        } => {
            if request_id != host.latest_reader_request_id() {
                return;
            }
            if catalog_epoch.is_some_and(|named| named != sd_library.catalog_epoch()) {
                host.send_required(&LibraryEvent::BookOpenFailed {
                    book_id,
                    catalog_mismatch: true,
                    catalog_epoch: Some(sd_library.catalog_epoch()),
                    request_tag: app_core::loaded_request_tag(request_id),
                });
                return;
            }
            let Some(index) =
                crate::library_sd::load_reader_entry(card, sd_library, index as usize)
            else {
                // A TOC read is not a book open. Keep any same-book metadata
                // on a refused read, but never report another book's chapters.
                if sd_library.loaded_reader_handle() != Some(index as usize) {
                    sd_library.reader_resolution_failed(index as usize);
                }
                // Even on failure the admitted request must settle the app's
                // chapter touch fence. Back or a jump can retry the reader.
                emit_chapters_loaded(host, sd_library, request_id, book_id);
                return;
            };
            rebind_pending_place_row(sd_library, pending_place, book_id, index);
            // The overview opens with the cursor on the current chapter, so
            // center the first TOC window there.
            let ok = book_build::ensure_toc_window(
                card,
                sd_library,
                index,
                sd_library.current_chapter() as usize,
                None,
                true,
            );
            if ok && sd_library.text_holds_toc() {
                *reading_reload_owed = ReadingReload::None;
            }
            slog!(
                "storage: chapters loaded book_id={} ok={} count={}",
                book_id,
                ok,
                sd_library.overview_chapter_count()
            );
            // Re-render the overview with the full list resident, syncing the
            // selection range to the full chapter count. The reader has not
            // moved, so the app's own page stands.
            emit_chapters_loaded(host, sd_library, request_id, book_id);
        }
        StorageCommand::JumpChapter {
            request_id,
            book_id,
            index,
            catalog_epoch,
            chapter,
            origin_chapter,
            origin_page,
            type_settings,
            portrait,
        } => {
            if request_id != host.latest_reader_request_id() {
                return;
            }
            if catalog_epoch.is_some_and(|named| named != sd_library.catalog_epoch()) {
                host.send_required(&LibraryEvent::BookOpenFailed {
                    book_id,
                    catalog_mismatch: true,
                    catalog_epoch: Some(sd_library.catalog_epoch()),
                    request_tag: app_core::loaded_request_tag(request_id),
                });
                return;
            }
            let relaid = sd_library.layout_pack_lost()
                || (sd_library.type_settings(), sd_library.portrait()) != (type_settings, portrait);
            book_build::adopt_layout(card, sd_library, font_metrics, type_settings, portrait);
            let row = match crate::library_sd::load_reader_entry_checked(
                card,
                sd_library,
                index as usize,
            ) {
                Ok(row) => row,
                Err(fault) => {
                    sd_library.reader_resolution_failed(index as usize);
                    sd_library.set_reader_fault(fault);
                    host.send_loaded(&LibraryEvent::BookOpenUnreadable {
                        book_id,
                        request_tag: app_core::loaded_request_tag(request_id),
                    });
                    return;
                }
            };
            let index = row as u16;
            if relaid {
                // A font pack rescan changed the typeface under the chapter
                // list. The resident section table still counts pages in the
                // old layout, so load the new layout's before the lookup.
                let scratch = host.ensure_scratch(epub_scratch);
                let outcome = book_build::build_or_load_book_cache(
                    card,
                    sd_library,
                    index as usize,
                    0,
                    0,
                    scratch,
                    font_metrics,
                );
                apply_build_outcome(background_build, outcome, book_id);
            }
            // Do not load the collapsed viewport here: it can be far from
            // the selected subsection. Keep the selected on-disk record in
            // the text arena before resolving its spine or page.
            let target_ready =
                book_build::ensure_toc_chapter(card, sd_library, index as usize, chapter as usize);
            if !target_ready {
                slog!(
                    "jump: chapter {} unavailable; restoring previous page",
                    chapter
                );
            }
            // A chapter the walk has not reached has no page yet, and its
            // lookup answers 0, the start of the book. The reader lands at
            // the furthest page built instead, and follows the walk to the
            // chapter the way a restored place does.
            let unbuilt_spine = (target_ready && sd_library.book_index_is_partial())
                .then(|| sd_library.overview_spine_not_built(chapter as usize))
                .flatten();
            // The page the reader chose may still be waiting in the
            // coalescer, and the landing record that follows would replace it
            // there. Land it first, so the place the hold keeps is the one
            // they were reading. A card that will not take it refuses the
            // jump: the reader goes back to that page, which stays owed for
            // the next flush to retry. Another book's record cannot be
            // replaced here, since this book's save waits behind it.
            let mut refused_at = None;
            if unbuilt_spine.is_some()
                && !flush_pending_progress_with_mode(
                    card,
                    sd_library,
                    pending_progress,
                    pending_progress_global_only,
                    last_progress_write,
                    pending_place,
                )
            {
                refused_at = pending_progress
                    .filter(|record| record.book_id == book_id)
                    .map(|record| (record.chapter, record.screen));
            }
            let (chapter, target_page) = if !target_ready {
                (origin_chapter, origin_page.min(u32::from(u16::MAX)) as u16)
            } else {
                match (refused_at, unbuilt_spine) {
                    (Some((reading_chapter, reading_page)), _) => {
                        slog!("jump: the reader's page would not save; staying on it");
                        (
                            reading_chapter,
                            reading_page.min(u32::from(u16::MAX)) as u16,
                        )
                    }
                    (None, Some(_)) => (
                        chapter,
                        sd_library
                            .advertised_page_count()
                            .saturating_sub(1)
                            .min(u32::from(u16::MAX)) as u16,
                    ),
                    (None, None) => (chapter, sd_library.overview_page_at(chapter as usize)),
                }
            };
            #[cfg(feature = "touch-ui")]
            let (chapter, target_page) = if catalog_epoch.is_some() && refused_at.is_some() {
                (origin_chapter, origin_page.min(u32::from(u16::MAX)) as u16)
            } else {
                (chapter, target_page)
            };
            let scratch = host.ensure_scratch(epub_scratch);
            let outcome = book_build::build_or_load_book_cache(
                card,
                sd_library,
                index as usize,
                chapter,
                target_page as usize,
                scratch,
                font_metrics,
            );
            apply_build_outcome(background_build, outcome, book_id);
            *reading_reload_owed = ReadingReload::None;
            // A failed build may have cleared the reader buffer. Touch jumps
            // first try to restore the actual origin, then the first page,
            // then the unreadable plate. Bezel jumps retain their old policy.
            let mut landed = target_page as u32;
            let mut fell_back_to_start = false;
            #[cfg(feature = "touch-ui")]
            let mut restored_origin =
                catalog_epoch.is_some() && (!target_ready || refused_at.is_some());
            #[cfg(feature = "touch-ui")]
            let recover_origin = catalog_epoch.map(|_| origin_page);
            #[cfg(not(feature = "touch-ui"))]
            let recover_origin = None;
            if !sd_library.covers_global_page(index as usize, landed) {
                match recover_jump_landing(landed, recover_origin, |page| {
                    load_target_page(
                        card,
                        host,
                        sd_library,
                        index,
                        page,
                        book_id,
                        epub_scratch,
                        font_metrics,
                        background_build,
                    )
                }) {
                    Some(JumpRecovery::Origin(page)) => {
                        landed = page;
                        #[cfg(feature = "touch-ui")]
                        {
                            restored_origin = true;
                        }
                    }
                    Some(JumpRecovery::Start) => {
                        slog!(
                            "jump: page {} would not load; falling back to the start of the book",
                            landed
                        );
                        landed = 0;
                        fell_back_to_start = true;
                        #[cfg(feature = "touch-ui")]
                        {
                            restored_origin = false;
                        }
                    }
                    None => {
                        slog!("jump: no page of this book would load");
                        host.send_loaded(&LibraryEvent::BookOpenUnreadable {
                            book_id,
                            request_tag: app_core::loaded_request_tag(request_id),
                        });
                        return;
                    }
                }
            }
            page_images_ready(
                card,
                host,
                sd_library,
                epub_scratch,
                index as usize,
                landed,
                request_id,
            );
            // Landed short of the chapter: wait for the walk to reach it, and
            // hold the stored place meanwhile, since the reader did not choose
            // the page they are on. Inexact with no progression is the
            // resolver's "top of this spine item", which is where a chapter
            // starts; an exact anchor would need the item's first offset.
            //
            // A refused jump leaves the reader where they were, so a wait
            // already holding that page still holds it. Only a jump that
            // went ahead replaces it; an emergency fallback to page 0 after
            // failing to reload the reader's page must also be held so page 0
            // cannot overwrite a pending or saved position.
            let accepted_target = refused_at.is_none() && target_ready;
            #[cfg(feature = "touch-ui")]
            let accepted_target = accepted_target && !restored_origin;
            if fell_back_to_start {
                *pending_place = Some(PendingPlace {
                    hold: app_core::storage_loop::PlaceHold::new(book_id, landed),
                    index,
                    source_identity: source_identity(sd_library, book_id),
                    place: book_build::SavedPlace::Place {
                        anchor: proto::anchor::ContentAnchor::at(0, 0),
                        exact: false,
                        progression: None,
                    },
                    refusals: 0,
                    stopped: true,
                    paused_away: false,
                    chosen: false,
                    awaiting_landing: false,
                    fallback_hold: true,
                    relayout_request_id: None,
                    resolved_page: None,
                    rebind_owed: false,
                    #[cfg(feature = "touch-ui")]
                    canceled_relayout: false,
                    #[cfg(feature = "touch-ui")]
                    deferred_pointer: None,
                    #[cfg(feature = "touch-ui")]
                    rollback_layout: None,
                });
            } else if accepted_target {
                *pending_place = unbuilt_spine.map(|spine| PendingPlace {
                    hold: app_core::storage_loop::PlaceHold::new(book_id, landed),
                    index,
                    source_identity: source_identity(sd_library, book_id),
                    place: book_build::SavedPlace::Place {
                        anchor: proto::anchor::ContentAnchor::at(spine, 0),
                        exact: false,
                        progression: None,
                    },
                    refusals: 0,
                    stopped: false,
                    paused_away: false,
                    chosen: true,
                    awaiting_landing: true,
                    fallback_hold: false,
                    relayout_request_id: None,
                    resolved_page: None,
                    rebind_owed: false,
                    #[cfg(feature = "touch-ui")]
                    canceled_relayout: false,
                    #[cfg(feature = "touch-ui")]
                    deferred_pointer: None,
                    #[cfg(feature = "touch-ui")]
                    rollback_layout: None,
                });
            }
            // The page came from the on-disk TOC, not from the app, so it
            // rides with the load rather than following as a second event.
            host.send_loaded(&LibraryEvent::Loaded {
                book_id,
                pages: sd_library.advertised_page_count(),
                complete: !sd_library.book_index_is_partial(),
                chapters: sd_library.chapter_count_for_ui(),
                current_chapter: sd_library.current_chapter(),
                chapter_pages: reader_cache::store::chapter_pages_for_event(sd_library),
                chapter_subsections: reader_cache::store::chapter_subsections_for_event(sd_library),
                position: Some(landed),
                // The page text is now readable, whether it is the chosen
                // target or an explicitly reported recovery page.
                text_replaced: true,
                request_tag: app_core::loaded_request_tag(request_id),
                layout_stamp: Some(app_core::LayoutStamp::for_settings(
                    sd_library.type_settings(),
                    sd_library.portrait(),
                )),
                #[cfg(feature = "touch-ui")]
                place_pending: pending_place_active(pending_place, book_id),
                #[cfg(feature = "touch-ui")]
                jump_landing: if fell_back_to_start {
                    app_core::JumpLanding::Fallback
                } else if restored_origin {
                    app_core::JumpLanding::OriginRestored
                } else {
                    app_core::JumpLanding::Chosen
                },
            });
        }
        StorageCommand::ReceiveUpload => {
            // Handled in the task loop before dispatch; reaching here means
            // the loop refused it already.
        }
        StorageCommand::StoreWifiCredentials(credentials) => {
            let record = proto::nvm::WifiCredentialsRecord {
                ssid: credentials.ssid,
                ssid_len: credentials.ssid_len,
                password: credentials.password,
                password_len: credentials.password_len,
            };
            let written = book_build::store_wifi_credentials(card, record);
            // Reacquire the card and use the exact boot-time read path before
            // telling the portal it may show success. This proves the record
            // survived handle/volume closure, closing the race where the
            // portal's success page beat a write that never actually landed
            // and the session-ending reset lost the credentials.
            let confirmed = written
                && book_build::load_wifi_credentials(card).is_some_and(|stored| stored == record);
            slog!(
                "storage: wifi credentials written={} confirmed={}",
                written,
                confirmed
            );
            host.wifi_storage_result(confirmed);
        }
        StorageCommand::StoreWifiApHint { ssid, hint } => {
            let record = proto::nvm::WifiApHintRecord {
                ssid_hash: proto::nvm::WifiApHintRecord::hash_ssid(ssid.as_str().as_bytes()),
                bssid: hint.bssid,
                channel: hint.channel,
            };
            // No confirmation channel, unlike the credentials: nothing waits
            // on this and a lost hint costs one scan.
            let written = book_build::store_wifi_ap_hint(card, record);
            slog!(
                "storage: wifi ap hint written={} channel={}",
                written,
                hint.channel
            );
        }
        StorageCommand::ForgetWifiCredentials => {
            let forgotten = book_build::forget_wifi_credentials(card);
            slog!("storage: wifi credentials forgotten={}", forgotten);
        }
        StorageCommand::ClearBookCache {
            request_id,
            index,
            browse_epoch,
        } => {
            // Deleting a cache dir out from under a background build would
            // leave it writing an index for section files that no longer
            // exist. Both halves of the walk go, not just the handle: leaving
            // the resume in the scratch would let the next open of this row
            // report `Carried` and schedule steps over a cache that is gone.
            //
            // Ended unconditionally, even though the clear may name a different
            // book than the one building. A walk is only ever an optimisation —
            // the worst case is one redundant rebuild — and "the handle and the
            // resume die together" is an invariant worth more than that.
            *background_build = None;
            if let Some(scratch) = epub_scratch.as_mut() {
                book_build::clear_build_resume(scratch);
            }
            // The row was picked in a folder this task may since have left,
            // which would leave a different book sitting under it. Refuse
            // rather than guess: the user can pick again from the list they
            // can actually see.
            //
            // A Library row is a row of the folder listing, not a catalog
            // index, so it is resolved the way an open resolves one: by the
            // identity its locator, root, and size give, which is what the
            // catalog record was written under. Reading it as a catalog index
            // would clear whatever book happened to sit at that number.
            let ok = if browse_epoch == sd_library.browse_epoch() {
                match reader_cache::browse::row_book(sd_library, index) {
                    Some((at, locator, size)) => {
                        // By the place the row named, for the same reason the
                        // open does: the identity derived from it is 32 bits
                        // and can collide, and clearing nothing is the mild
                        // end of that.
                        match crate::library_sd::find_index_by_locator(
                            card,
                            at,
                            locator.as_str(),
                            size,
                        ) {
                            crate::library_sd::CatalogRow::Found(row) => {
                                book_build::clear_book_cache(card, sd_library, row)
                            }
                            // Clearing a cache is not worth a rebuild, and a
                            // catalog that would not answer is not worth
                            // anything. Both report nothing cleared.
                            crate::library_sd::CatalogRow::Rebuild
                            | crate::library_sd::CatalogRow::Unreadable => false,
                        }
                    }
                    // A folder, or a row the resident page does not cover.
                    None => false,
                }
            } else {
                slog!(
                    "storage: clear cache index={} stale browse epoch={} now={}",
                    index,
                    browse_epoch,
                    sd_library.browse_epoch()
                );
                false
            };
            slog!(
                "storage: clear cache request={} index={} ok={}",
                request_id,
                index,
                ok
            );
            host.send(&LibraryEvent::CacheCleared { request_id, ok });
        }
        StorageCommand::ChooseLibraryRow {
            request_id,
            index,
            browse_epoch,
        } => {
            // The row was picked in a folder this task may since have left: a
            // scan takes browsing back to the root, and the same row number
            // there names a different child of a different place. Refuse
            // rather than guess, and the reader picks again from the list
            // they can see.
            let choice = if browse_epoch == sd_library.browse_epoch() {
                crate::library_sd::choose_library_row(card, sd_library, index, portrait)
            } else {
                slog!(
                    "storage: choose row={} stale browse epoch={} now={}",
                    index,
                    browse_epoch,
                    sd_library.browse_epoch()
                );
                crate::library_sd::RowChoice::Failed
            };
            match choice {
                crate::library_sd::RowChoice::Entered(listing) => {
                    host.send_required(&LibraryEvent::FolderListed {
                        request_id: Some(request_id),
                        browse_epoch: sd_library.browse_epoch(),
                        depth: listing.depth,
                        count: listing.count,
                        books: listing.books,
                        selection: listing.selection,
                    });
                    request_stale_catalog_refresh(host, sd_library);
                }
                crate::library_sd::RowChoice::Book(index) => {
                    // Answer and stop. The app owns opening: it commits the
                    // reader request id a later open is checked against, arms
                    // the gate that keeps input off the panel until the book
                    // lands, and keeps the rollback that puts the reader back
                    // if the command is refused. An open sent from here would
                    // have none of that, and would carry an id from the browse
                    // counter that the staleness check reads as old.
                    host.send_required(&LibraryEvent::RowIsBook {
                        request_id,
                        index,
                        catalog_epoch: sd_library.catalog_epoch(),
                    });
                }
                crate::library_sd::RowChoice::Failed => {
                    host.send_required(&LibraryEvent::RowFailed { request_id });
                }
                crate::library_sd::RowChoice::Stale { at, locator, size } => {
                    // A book the card holds and the catalog does not, because
                    // boot keeps a snapshot that still loads and a computer
                    // can add or move books while the device is off. Rebuild
                    // rather than tell a reader that a book they can see
                    // cannot be opened. Only a card edited since the last
                    // scan pays for this, once, which is what keeps every
                    // other boot on the warm snapshot.
                    //
                    // The scan drops the pages the coalesced position is
                    // anchored to, so that goes to the card first.
                    if !flush_pending_progress_with_mode(
                        card,
                        sd_library,
                        pending_progress,
                        pending_progress_global_only,
                        last_progress_write,
                        pending_place,
                    ) {
                        slog!("sd: the reading position would not save; not scanning over it");
                        // Nothing moved, and the page is still resident for
                        // the next pick to write.
                        host.send_required(&LibraryEvent::RowFailed { request_id });
                        return;
                    }
                    // Say so before the scan, then hand it back: the caller
                    // paints the note while it still has the bus.
                    host.send(&LibraryEvent::Rescanning { request_id });
                    *pending_rescan = Some(PendingRescan {
                        request_id,
                        at,
                        locator,
                        size,
                    });
                }
            }
        }
        StorageCommand::LeaveLibraryFolder {
            request_id,
            browse_epoch,
        } => {
            let listed = if browse_epoch == sd_library.browse_epoch() {
                crate::library_sd::leave_library_folder(card, sd_library, portrait)
            } else {
                slog!(
                    "storage: leave folder stale browse epoch={} now={}",
                    browse_epoch,
                    sd_library.browse_epoch()
                );
                None
            };
            match listed {
                Some(listing) => {
                    host.send_required(&LibraryEvent::FolderListed {
                        request_id: Some(request_id),
                        browse_epoch: sd_library.browse_epoch(),
                        depth: listing.depth,
                        count: listing.count,
                        books: listing.books,
                        selection: listing.selection,
                    });
                    request_stale_catalog_refresh(host, sd_library);
                }
                None => host.send_required(&LibraryEvent::RowFailed { request_id }),
            }
        }
        StorageCommand::ShowBookFolder { request_id } => {
            match crate::library_sd::show_loaded_book_folder(card, sd_library, portrait) {
                Some(listing) => {
                    host.send_required(&LibraryEvent::FolderListed {
                        request_id: Some(request_id),
                        browse_epoch: sd_library.browse_epoch(),
                        depth: listing.depth,
                        count: listing.count,
                        books: listing.books,
                        selection: listing.selection,
                    });
                    request_stale_catalog_refresh(host, sd_library);
                }
                // Nothing moved, so the Library shows the folder it was in.
                None => host.send_required(&LibraryEvent::RowFailed { request_id }),
            }
        }
        StorageCommand::StoreFrontlight { brightness, warmth } => {
            // Frontlight-only writes never create or overwrite book position
            // records, including while boot restore or an open is in flight.
            frontlight.sync_values(card, brightness, warmth, true);
        }
        StorageCommand::StoreSettings {
            state: mut settings,
        } => {
            settle_typeface(sd_library, &mut settings);
            sd_library.set_image_mode(settings.image_mode);
            if let Some(mut pending) = *pending_progress {
                book_build::apply_global_settings(&mut pending, sd_library, settings);
                *pending_progress = Some(pending);
                *pending_settings = None;
                let _ = flush_pending_progress_with_mode(
                    card,
                    sd_library,
                    pending_progress,
                    pending_progress_global_only,
                    last_progress_write,
                    pending_place,
                );
            } else if book_build::store_global_settings(card, sd_library, settings) {
                *pending_settings = None;
            } else {
                *pending_settings = Some(settings);
            }
        }
        StorageCommand::StoreProgress {
            state: mut persisted,
            catalog_epoch,
        } => {
            settle_typeface(sd_library, &mut persisted);
            if let Some(named) = catalog_epoch {
                if named != sd_library.catalog_epoch() {
                    slog!(
                        "storage: dropping stale progress write book_id={} epoch={} current={}",
                        persisted.book_id,
                        named,
                        sd_library.catalog_epoch()
                    );
                    return;
                }
            }
            sd_library.set_image_mode(persisted.image_mode);
            // Full reader-position writes may have been queued before a more
            // recent frontlight-only edit. Only StoreFrontlight owns LIGHTA/B,
            // so stale progress never rolls the light settings backwards.
            let record = record_for_persisted(sd_library, persisted);
            // Classify the older record before acknowledging this page:
            // PlaceHold::saved can forget the previous provisional page.
            let older_held = pending_progress.is_some_and(|pending| {
                pending.book_id == record.book_id && progress_is_held(pending_place, &pending)
            });
            // Clear superseded hold immediately on navigation, before coalescing.
            retire_superseded_place(pending_place, &record);
            // Drop records with no source identity since they cannot be written.
            if app_core::ReaderSource::from_book_id(record.book_id).is_sd()
                && (record.source_hash, record.source_size) == (0, 0)
            {
                slog!(
                    "storage: dropping a progress record with no source identity book_id={}",
                    record.book_id
                );
                return;
            }
            // Coalesce same-context page turns; anything beyond the screen
            // number changing (book, chapter, orientation, policy) is rare
            // and worth landing immediately. A pending record for the same
            // book is superseded by the new one; only a different book's
            // pending position must be preserved first.
            let context_changed = pending_progress
                .map(|pending| {
                    AppStateRecord {
                        screen: record.screen,
                        ..pending
                    } != record
                })
                .unwrap_or(false);
            let due = last_progress_write
                .map(|written| written.elapsed().as_secs() >= PROGRESS_WRITE_MIN_SECS)
                .unwrap_or(true);
            if pending_progress
                .map(|pending| pending.book_id != record.book_id)
                .unwrap_or(false)
                && !flush_pending_progress_with_mode(
                    card,
                    sd_library,
                    pending_progress,
                    pending_progress_global_only,
                    last_progress_write,
                    pending_place,
                )
            {
                // The other book's position couldn't land; overwriting the
                // pending record now would silently discard it.
                slog!("storage: progress context switch deferred after write failure");
                return;
            }
            let may_replace = place_may_be_replaced(pending_place, &record);
            if !may_replace {
                if let Some(mut pending) = *pending_progress {
                    if pending.book_id == record.book_id && !older_held {
                        // Preserve an earlier confirmed save, not a provisional
                        // page the hold protects. Carry global settings forward.
                        book_build::apply_global_settings(&mut pending, sd_library, persisted);
                        *pending_progress = Some(pending);
                        *pending_settings = None;
                        let global_only = *pending_progress_global_only;
                        if context_changed || due {
                            // This is an older confirmed record, not a new
                            // navigation. Leave the current hold intact.
                            let stored = if global_only {
                                book_build::store_global_state(card, pending)
                            } else {
                                book_build::store_app_state(card, sd_library, pending, true)
                            };
                            if stored {
                                *pending_progress = None;
                                *pending_progress_global_only = false;
                                *last_progress_write = Some(Instant::now());
                            }
                        }
                        return;
                    }
                    // A coalesced provisional page is superseded by the
                    // current held record. The normal path below persists
                    // settings/mirror only and cannot replace the saved place.
                }
            }
            *pending_settings = None;
            if context_changed || due {
                let progress_start = Instant::now();
                let stored = book_build::store_app_state(card, sd_library, record, may_replace);
                if stored {
                    *pending_progress = None;
                    *pending_progress_global_only = false;
                    *last_progress_write = Some(Instant::now());
                } else {
                    *pending_progress = Some(record);
                    *pending_progress_global_only = sd_library.layout_pack_lost();
                }
                bench_log!(
                    "bench: storage_progress action=write ok={} book_id={} page={} elapsed_ms={} t_ms={}",
                    stored,
                    record.book_id,
                    record.screen,
                    progress_start.elapsed().as_millis(),
                    Instant::now().as_millis(),
                );
            } else {
                *pending_progress = Some(record);
                *pending_progress_global_only = sd_library.layout_pack_lost();
                bench_log!(
                    "bench: storage_progress action=coalesce book_id={} page={} t_ms={}",
                    record.book_id,
                    record.screen,
                    Instant::now().as_millis(),
                );
            }
        }
    }
}

/// Step one of a book-open transaction: get the departing book's page onto
/// the card, and clear anything the coalescer was still holding for it.
///
/// Returns whether the open may proceed. A refusal leaves the reader entirely
/// on the old book, with that book's position still owed and retried by the
/// next flush — there is no half-applied switch to reconcile later, which is
/// what lets the pending state stay a single latest-value slot.
pub fn close_out_departing_book(
    card: &mut impl Card,
    sd_library: &ReaderStore,
    pending_progress: &mut Option<AppStateRecord>,
    last_progress_write: &mut Option<Instant>,
    pending_place: &mut Option<PendingPlace>,
    previous: PersistedAppState,
) -> bool {
    let mut global_only = false;
    close_out_departing_book_with_mode(
        card,
        sd_library,
        pending_progress,
        &mut global_only,
        last_progress_write,
        pending_place,
        previous,
    )
}

fn close_out_departing_book_with_mode(
    card: &mut impl Card,
    sd_library: &ReaderStore,
    pending_progress: &mut Option<AppStateRecord>,
    pending_progress_global_only: &mut bool,
    last_progress_write: &mut Option<Instant>,
    pending_place: &mut Option<PendingPlace>,
    previous: PersistedAppState,
) -> bool {
    // A coalesced record for another book still has to land: it names that
    // book in the global state file, and this transaction is about to point
    // that file somewhere else.
    if pending_progress.is_some_and(|pending| pending.book_id != previous.book_id)
        && !flush_pending_progress_with_mode(
            card,
            sd_library,
            pending_progress,
            pending_progress_global_only,
            last_progress_write,
            pending_place,
        )
    {
        return false;
    }
    // A book the store holds nothing under was neither opened nor restored
    // this session, so its position is already on the card and the page in
    // hand is a default. Writing it would put that guess over the real one,
    // or under whatever book a rescan has since put at that row.
    if ReaderSource::from_book_id(previous.book_id).is_sd()
        && !sd_library.holds_book(previous.book_id)
    {
        slog!(
            "storage: nothing held for departing book_id={}; nothing to close out",
            previous.book_id
        );
        if !*pending_progress_global_only {
            *pending_progress = None;
        }
        return true;
    }
    let record = record_for_persisted(sd_library, previous);
    if progress_is_held(pending_place, &record) {
        if let Some(pending) = *pending_progress {
            if *pending_progress_global_only || !progress_is_held(pending_place, &pending) {
                // The departing page is only a recovery/restore landing, whereas a
                // global-only pointer retry still owes STATEA/STATEB persistence.
                let stored = if *pending_progress_global_only {
                    book_build::store_global_state(card, pending)
                } else {
                    book_build::store_app_state(card, sd_library, pending, true)
                };
                if !stored {
                    return false;
                }
                *last_progress_write = Some(Instant::now());
            }
            // Held provisional records do not owe a new durable place.
            *pending_progress = None;
            *pending_progress_global_only = false;
        }
        return true;
    }
    let start = Instant::now();
    // The departing position supersedes any older same-book save.
    let stored = book_build::store_book_position(
        card,
        sd_library,
        record,
        place_may_be_replaced(pending_place, &record),
    );
    bench_log!(
        "bench: store_book_position ok={} book_id={} page={} elapsed_ms={} t_ms={}",
        stored,
        record.book_id,
        record.screen,
        start.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
    if stored {
        // Whatever the coalescer held for this book is now on the card, and
        // the global half of it is about to be rewritten by step three —
        // unless an earlier TypeRelayout global-only retry is still owed.
        if !*pending_progress_global_only {
            *pending_progress = None;
        }
    } else {
        // Keep it owed so the next flush retries it; the reader is staying on
        // this book, so the record is still the right one to write.
        *pending_progress = Some(record);
        *pending_progress_global_only = false;
    }
    stored
}

pub fn source_identity(library: &ReaderStore, book_id: u32) -> (u32, u32) {
    library.persisted_identity(book_id)
}

pub fn record_for_persisted(library: &ReaderStore, state: PersistedAppState) -> AppStateRecord {
    // The loaded book's own identity when the state is for it, not its row's:
    // the catalog may have been rebuilt under that row since it opened.
    let (source_hash, source_size) = library.persisted_identity(state.book_id);
    let chapter = if ReaderSource::from_book_id(state.book_id).is_sd()
        && library.loaded_reader_handle() == ReaderStore::selected_book_index(state.book_id)
    {
        library.current_chapter()
    } else {
        state.chapter
    };
    let (font_family, font_pack) = book_build::typeface_for_record(library, state.font_family);
    AppStateRecord {
        book_id: state.book_id,
        chapter,
        screen: state.screen,
        shell_orientation: state.shell_orientation,
        reading_orientation: state.reading_orientation,
        refresh_policy: state.refresh_policy,
        font_size: state.font_size,
        line_spacing: state.line_spacing,
        font_weight: state.font_weight,
        font_family,
        front_buttons: state.front_buttons,
        alignment: proto::nvm::pack_clock_format(
            proto::nvm::pack_margins(
                proto::nvm::pack_alignment_and_image_mode(state.alignment, state.image_mode),
                state.margins,
            ),
            state.clock_format,
        ),
        source_hash,
        source_size,
        font_pack,
        // Freshly derived from the active entry, so always the current
        // interpretation; the flag exists for records read back from the
        // card.
        legacy_source_identity: false,
    }
}

/// Where the reader is in the book at `index`.
///
/// The book's own place and position files are authoritative. They are written
/// when that book is saved or left and read when it is restored or opened, so
/// they can only ever describe this book — which is the whole point of keeping
/// them: the global state record is a single slot that names one book, and
/// reading position out of it is what let a stale record hand one book's page
/// to another or lag behind a completed per-book save.
///
/// The record's own `chapter`/`screen` are a mirror, still written so MarigoldOS
/// (which reads position from the global file) keeps resuming from cards this
/// firmware wrote. They are consulted only when the per-book files are missing or
/// fail their checksum, and they are safe in that role because the identity that
/// selected this book came from the very same record.
pub fn book_position(
    card: &mut impl Card,
    library: &ReaderStore,
    index: u16,
    mirror: AppStateRecord,
) -> (u16, u32) {
    match book_build::load_position(card, library, usize::from(index)) {
        Some(position) => position,
        None => {
            slog!(
                "restore: no per-book position for index={}; using the global mirror",
                index
            );
            (mirror.chapter, mirror.screen)
        }
    }
}

/// The saved settings alone, for a restore that has no book to name. Sent
/// even then, or the next save writes the defaults over them.
fn settings_restored(library: &ReaderStore, record: &AppStateRecord) -> LibraryEvent {
    let (alignment, image_mode) = proto::nvm::unpack_alignment_and_image_mode(record.alignment);
    LibraryEvent::SettingsRestored {
        reading_orientation: record.reading_orientation,
        refresh_policy: record.refresh_policy,
        font_size: record.font_size,
        line_spacing: record.line_spacing,
        font_weight: record.font_weight,
        font_family: book_build::typeface_of_record(library, record),
        front_buttons: record.front_buttons,
        alignment,
        image_mode,
        margins: proto::nvm::unpack_margins(record.alignment),
        clock_format: proto::nvm::unpack_clock_format(record.alignment),
    }
}

/// Whether durable reader state has been handed to the app this boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StateRestore {
    /// Not yet tried: no catalog with entries has landed.
    #[default]
    Pending,
    /// Handed over, or there was nothing to hand over.
    Done,
    /// Tried, and the catalog held no book under the saved identity, usually
    /// because the book moved on a computer, or the row that matched holds
    /// another file now. The settings were sent anyway.
    Missed,
    /// The snapshot's row for the saved book no longer holds it: the file was
    /// moved, deleted or replaced while the device was off. A scan is queued
    /// and nothing has been sent, settings included; the restore runs once
    /// more after the scan, as a boot with no snapshot does. The row is marked
    /// unbacked meanwhile, and stays so if the scan fails, so no open answers
    /// from its cache.
    AfterScan,
}

/// One boot-time attempt to map durable reader state back onto the scanned
/// catalog by stable source identity (path hash + byte size) and hand the
/// saved position to the app as a `Restored` event. The volatile book id
/// stored in the record is never trusted directly.
///
/// `retry_missed` retries a lookup that found nothing, after a rescan. Only
/// a caller about to name the book to open may set it, because `Restored`
/// changes the current book. A restore that found the saved book gone from
/// its row ([`StateRestore::AfterScan`]) runs again after the next scan
/// whatever the caller passes, and names no book if one was opened since.
pub fn restore_saved_state(
    card: &mut impl Card,
    host: &mut impl Host,
    library: &mut ReaderStore,
    state_restored: &mut StateRestore,
    retry_missed: bool,
) {
    let _ = restore_book(card, host, library, state_restored, retry_missed);
}

/// [`restore_saved_state`], returning the book it named to the app.
fn restore_book(
    card: &mut impl Card,
    host: &mut impl Host,
    library: &mut ReaderStore,
    state_restored: &mut StateRestore,
    retry_missed: bool,
) -> Option<RestoredBook> {
    let after_scan = *state_restored == StateRestore::AfterScan;
    let due = match *state_restored {
        StateRestore::Pending | StateRestore::AfterScan => true,
        StateRestore::Missed => retry_missed,
        StateRestore::Done => false,
    };
    if !due || (library.catalog_is_empty() && !after_scan) {
        return None;
    }
    *state_restored = StateRestore::Done;
    in_one_session(card, |card| {
        restore_from_card(card, host, library, state_restored, after_scan)
    })
}

/// [`restore_book`] once it is due, all in the caller's session.
#[inline(never)]
fn restore_from_card(
    card: &mut impl Card,
    host: &mut impl Host,
    library: &mut ReaderStore,
    state_restored: &mut StateRestore,
    after_scan: bool,
) -> Option<RestoredBook> {
    let Some(record) = book_build::load_app_state(card) else {
        slog!("restore: no usable durable state");
        return None;
    };
    book_build::hold_unlisted_font_pack(library, &record);
    let (_, restored_image_mode) = proto::nvm::unpack_alignment_and_image_mode(record.alignment);
    // The settings are still owed after the scan. A scan that emptied the
    // catalog has no book to name, and a book the reader opened meanwhile is
    // not taken away from them.
    if after_scan && (library.catalog_is_empty() || library.loaded_book_snapshot().is_some()) {
        *state_restored = StateRestore::Missed;
        library.set_image_mode(restored_image_mode);
        host.send_required(&settings_restored(library, &record));
        return None;
    }
    let Some(index) = crate::library_sd::find_index_by_identity(
        card,
        record.source_hash,
        record.source_size,
        record.legacy_source_identity,
    ) else {
        slog!(
            "restore: no catalog match hash={:08x} size={}",
            record.source_hash,
            record.source_size
        );
        *state_restored = StateRestore::Missed;
        // Send the settings even without the book, or the next save writes
        // the defaults over them.
        library.set_image_mode(restored_image_mode);
        host.send_required(&settings_restored(library, &record));
        return None;
    };
    // Stage the restored book's catalog entry so the position, colophon, and
    // page-count reads below resolve it, and so the first Home paint names it
    // before any open.
    crate::library_sd::load_active_entry(card, library, usize::from(index));
    // A computer may have moved, deleted or replaced the snapshot's book while
    // the device was off, and Continue would answer from a cache the card no
    // longer backs. Wait for a scan to say where it went, sending nothing:
    // the settings would be saved at once under no book, over the identity
    // the scan needs to prove a move.
    let staged = crate::library_sd::staged_file(card, library, usize::from(index));
    if matches!(
        staged,
        crate::library_sd::StagedFile::Replaced | crate::library_sd::StagedFile::Gone
    ) {
        // Home names a catalog row whatever the restore sends, and a row the
        // card no longer backs must not open from its cache: not before the
        // scan, and not after one that failed and left this catalog standing.
        // A scan that lands replaces the catalog and the mark with it.
        library.mark_unbacked(usize::from(index));
        // Here after the scan only if it did not land and the old catalog
        // stands. A failed refresh is not retried, so waiting on would hold
        // the settings back for good and the next save would write the
        // defaults over them. A position write that refused the scan never
        // gets here: the restore stays owed until the retried scan.
        if after_scan {
            slog!(
                "restore: index={} still not on the card after the scan",
                index
            );
            *state_restored = StateRestore::Missed;
            library.set_image_mode(restored_image_mode);
            host.send_required(&settings_restored(library, &record));
            return None;
        }
        slog!(
            "restore: index={} is not the saved book on the card ({:?}); rescanning",
            index,
            staged
        );
        *state_restored = StateRestore::AfterScan;
        host.requeue(StorageCommand::RefreshCatalog);
        return None;
    }
    // The app is about to hold this book under `index` without opening it,
    // and staging the row under the Library cursor replaces the active entry.
    // Without this, the save as the reader leaves it has no identity to name.
    if !library.adopt_active_as_reading_book(usize::from(index)) {
        slog!(
            "restore: index={} not staged; its departure cannot be saved",
            index
        );
    }
    let (chapter, screen) = book_position(card, library, index, record);
    slog!(
        "restore: index={} chapter={} screen={}",
        index,
        chapter,
        screen
    );
    // Resolve the chapter title now so wake-to-Home (rendered before the book
    // is opened) names the chapter; without this the colophon shows a numeral
    // until the book is first opened this session.
    book_build::load_chapter_title(card, usize::from(index), chapter, library);
    // The book's total page count, so the Home progress bar has a denominator
    // on wake before the book is opened (read from the cache index header).
    let page_count =
        book_build::restore_book_page_count(card, usize::from(index), library, &record);
    let (alignment, image_mode) = proto::nvm::unpack_alignment_and_image_mode(record.alignment);
    library.set_image_mode(image_mode);
    let event = LibraryEvent::Restored {
        book_id: ReaderSource::sd(index).book_id(),
        catalog_epoch: library.catalog_epoch(),
        chapter,
        page: screen,
        page_count,
        reading_orientation: record.reading_orientation,
        refresh_policy: record.refresh_policy,
        font_size: record.font_size,
        line_spacing: record.line_spacing,
        font_weight: record.font_weight,
        font_family: book_build::typeface_of_record(library, &record),
        front_buttons: record.front_buttons,
        alignment,
        image_mode,
        margins: proto::nvm::unpack_margins(record.alignment),
        clock_format: proto::nvm::unpack_clock_format(record.alignment),
    };
    host.send_required(&event);
    let (type_settings, portrait) =
        app_core::ReaderState::layout_after_restore(&event, library.font_pack_count())?;
    Some(RestoredBook {
        index,
        page: screen,
        type_settings,
        portrait,
    })
}

struct ScanBooksOutcome {
    #[cfg(feature = "touch-ui")]
    retired_place_wait: Option<LibraryEvent>,
    reader_lookup_refused: Option<bool>,
}

impl ScanBooksOutcome {
    fn send_retired_wait(self, host: &mut impl Host) {
        #[cfg(feature = "touch-ui")]
        if let Some(event) = self.retired_place_wait {
            host.send_required(&event);
        }
        #[cfg(not(feature = "touch-ui"))]
        let _ = host;
    }
}

/// Scan the card after writing any coalesced position, or not at all. The
/// scan borrows the text arena and drops the resident pages, after which the
/// reader's page has no anchor and its place record cannot be written. `None`
/// when the write was refused, which leaves it owed and the pages resident.
fn scan_books_after_flush(
    card: &mut impl Card,
    sd_library: &mut ReaderStore,
    pending_progress: &mut Option<AppStateRecord>,
    pending_progress_global_only: &mut bool,
    last_progress_write: &mut Option<Instant>,
    pending_place: &mut Option<PendingPlace>,
    catalog_refresh: &mut CatalogRefresh,
) -> Option<ScanBooksOutcome> {
    if !flush_pending_progress_with_mode(
        card,
        sd_library,
        pending_progress,
        pending_progress_global_only,
        last_progress_write,
        pending_place,
    ) {
        slog!("sd: the reading position would not save; not scanning over it");
        return None;
    }
    // A scan that lands is the refresh any refused one was owed. One that
    // fails leaves it as it was: still owed after a pick's scan, and settled
    // by the RefreshCatalog arm after the refresh's own.
    let epoch = sd_library.catalog_epoch();
    // Snapshot the hold's owner before the scan can change its locator
    // identity. Only the retained loaded owner, not a catalog row, proves
    // that follow_move is changing this hold's copy.
    let held_owner = pending_place.as_ref().is_some_and(|waiting| {
        sd_library.loaded_book_identity(waiting.hold.book_id()) == Some(waiting.source_identity)
    });
    if crate::library_sd::scan_books(card, sd_library) {
        *catalog_refresh = CatalogRefresh::default();
    }
    #[cfg(feature = "touch-ui")]
    let mut retired_place_wait = None;
    let mut reader_lookup_refused = None;
    if sd_library.catalog_epoch() != epoch {
        if let Some(handle) = sd_library.reader_handle() {
            let lookup = crate::library_sd::load_reader_entry_checked(card, sd_library, handle);
            reader_lookup_refused = Some(lookup == Err(ReaderFault::Card));
            let retired =
                rebind_place_after_scan(sd_library, pending_place, handle, held_owner, lookup);
            #[cfg(feature = "touch-ui")]
            {
                retired_place_wait = retired;
            }
            #[cfg(not(feature = "touch-ui"))]
            let _ = retired;
        }
    }
    Some(ScanBooksOutcome {
        #[cfg(feature = "touch-ui")]
        retired_place_wait,
        reader_lookup_refused,
    })
}

/// Rebind a held place to its book's row after a scan advanced the catalog
/// epoch, returning the mismatch reply owed when the wait had to stop. A card
/// refusal is not a mismatch: the wait stays live with `rebind_owed` set.
fn rebind_place_after_scan(
    sd_library: &ReaderStore,
    pending_place: &mut Option<PendingPlace>,
    handle: usize,
    held_owner: bool,
    lookup: Result<usize, ReaderFault>,
) -> Option<LibraryEvent> {
    let waiting = pending_place.as_mut()?;
    let book_id = ReaderSource::sd(u16::try_from(handle).ok()?).book_id();
    if !held_owner || waiting.hold.book_id() != book_id {
        return None;
    }
    // Only follow_move can change this retained identity during the scan.
    // Rebind to the verified loaded row, not to whatever took the old index.
    let identity = sd_library.loaded_book_identity(book_id);
    let moved = identity.is_some_and(|id| id != waiting.source_identity);
    if let Some(identity) = identity {
        waiting.source_identity = identity;
    }
    waiting.rebind_owed = !moved && lookup == Err(ReaderFault::Card);
    if waiting.rebind_owed {
        slog!("restore: the card refused the place's rebind; asking again later");
        return None;
    }
    let rebound = lookup
        .ok()
        .filter(|&row| sd_library.loaded_reader_row(book_id) == Some(row));
    if let Some(row) = rebound {
        waiting.index = row as u16;
        if !moved {
            return None;
        }
    }
    // The wait is about to stop, so a later background slice cannot send its
    // usual mismatch reply. Return it so callers emit it after Scanned
    // (updating library_count first) and still settle the wait if Scanned is
    // dropped. Type relayouts have their own tagged reply in
    // retire_relayout_after_scan.
    let reply =
        (cfg!(feature = "touch-ui") && !waiting.stopped && waiting.relayout_request_id.is_none())
            .then(|| LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: true,
                catalog_epoch: Some(sd_library.catalog_epoch()),
                request_tag: 0,
            });
    // A move retires the old locator's pagination; a lookup that answered
    // with another row likewise cannot resolve the anchor. Stop asking, but
    // keep the persistence hold on a page the reader did not choose.
    waiting.stopped = true;
    waiting.paused_away = false;
    waiting.resolved_page = None;
    reply
}

pub fn flush_pending_progress(
    card: &mut impl Card,
    sd_library: &ReaderStore,
    pending_progress: &mut Option<AppStateRecord>,
    last_progress_write: &mut Option<Instant>,
    pending_place: &mut Option<PendingPlace>,
) -> bool {
    let mut global_only = false;
    flush_pending_progress_with_mode(
        card,
        sd_library,
        pending_progress,
        &mut global_only,
        last_progress_write,
        pending_place,
    )
}

fn flush_pending_progress_with_mode(
    card: &mut impl Card,
    sd_library: &ReaderStore,
    pending_progress: &mut Option<AppStateRecord>,
    pending_progress_global_only: &mut bool,
    last_progress_write: &mut Option<Instant>,
    pending_place: &mut Option<PendingPlace>,
) -> bool {
    if let Some(record) = *pending_progress {
        let start = Instant::now();
        let stored = if *pending_progress_global_only {
            book_build::store_global_state(card, record)
        } else {
            let fallback_bypass = pending_place.as_ref().is_some_and(|w| {
                w.fallback_hold
                    && w.hold.verdict(record.book_id, record.screen)
                        == app_core::storage_loop::HoldVerdict::Superseded
            });
            let may_replace = if fallback_bypass {
                true
            } else {
                place_may_be_replaced(pending_place, &record)
            };
            book_build::store_app_state(card, sd_library, record, may_replace)
        };
        if stored {
            *pending_progress = None;
            *pending_progress_global_only = false;
            *last_progress_write = Some(Instant::now());
        }
        bench_log!(
            "bench: storage_progress action=flush ok={} book_id={} page={} elapsed_ms={} t_ms={}",
            stored,
            record.book_id,
            record.screen,
            start.elapsed().as_millis(),
            Instant::now().as_millis(),
        );
        stored
    } else {
        *pending_progress_global_only = false;
        true
    }
}

pub fn flush_pending_settings(
    card: &mut impl Card,
    sd_library: &ReaderStore,
    pending_settings: &mut Option<PersistedAppState>,
) -> bool {
    let Some(settings) = *pending_settings else {
        return true;
    };
    if book_build::store_global_settings(card, sd_library, settings) {
        *pending_settings = None;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};

    #[test]
    fn failed_zero_target_retries_zero_after_distinct_origin_refuses() {
        let mut attempts = heapless::Vec::<u32, 2>::new();
        let recovered = recover_jump_landing(0, Some(18), |page| {
            attempts.push(page).unwrap();
            page == 0
        });
        assert_eq!(attempts.as_slice(), &[18, 0]);
        assert_eq!(recovered, Some(JumpRecovery::Start));

        attempts.clear();
        let recovered = recover_jump_landing(0, Some(18), |page| {
            attempts.push(page).unwrap();
            true
        });
        assert_eq!(attempts.as_slice(), &[18]);
        assert_eq!(recovered, Some(JumpRecovery::Origin(18)));

        // Bezel policy: zero has already failed and there is no origin retry.
        assert_eq!(
            recover_jump_landing(0, None, |_| panic!("unexpected retry")),
            None
        );
        assert_eq!(
            recover_jump_landing(40, None, |page| page == 0),
            Some(JumpRecovery::Start)
        );
        assert_eq!(recover_jump_landing(0, Some(18), |_| false), None);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn deferred_landing_distinguishes_chosen_zero_from_recovery() {
        use app_core::JumpLanding;

        // The same deferred resolver and disposition conversion used by
        // both background Loaded senders. Only page zero is readable.
        let mut attempts = heapless::Vec::<u32, 3>::new();
        let chosen = resolve_deferred_landing(0, 18, |page| {
            attempts.push(page).unwrap();
            page == 0
        });
        assert_eq!(attempts.as_slice(), &[0]);
        assert_eq!(chosen, PlaceOutcome::Moved(0));
        assert_eq!(chosen.jump_landing(), JumpLanding::Chosen);

        attempts.clear();
        let recovered = resolve_deferred_landing(40, 18, |page| {
            attempts.push(page).unwrap();
            page == 0
        });
        assert_eq!(attempts.as_slice(), &[40, 18, 0]);
        assert_eq!(recovered, PlaceOutcome::Fallback(0));
        assert_eq!(recovered.jump_landing(), JumpLanding::Fallback);

        attempts.clear();
        let waiting = resolve_deferred_landing(40, 18, |page| {
            attempts.push(page).unwrap();
            page == 18
        });
        assert_eq!(attempts.as_slice(), &[40, 18]);
        assert_eq!(waiting, PlaceOutcome::Waiting);
        assert_eq!(
            resolve_deferred_landing(40, 18, |_| false),
            PlaceOutcome::Unreadable
        );
    }

    #[derive(Debug)]
    struct DummyError;

    impl core::fmt::Display for DummyError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("dummy")
        }
    }

    impl core::error::Error for DummyError {}

    struct DummyDevice;

    impl BlockDevice for DummyDevice {
        type Error = DummyError;
        fn read(
            &self,
            _blocks: &mut [Block],
            _start_block_idx: BlockIdx,
        ) -> Result<(), DummyError> {
            Err(DummyError)
        }
        fn write(&self, _blocks: &[Block], _start_block_idx: BlockIdx) -> Result<(), DummyError> {
            Err(DummyError)
        }
        fn num_blocks(&self) -> Result<BlockCount, DummyError> {
            Err(DummyError)
        }
    }

    struct FailingCard {
        sessions: usize,
    }

    impl Card for FailingCard {
        type Device<'a> = DummyDevice;
        fn with_root<R>(
            &mut self,
            _f: impl for<'a> FnOnce(&crate::card::Root<'a, Self::Device<'a>>) -> R,
        ) -> Result<R, crate::card::SessionError> {
            self.sessions += 1;
            Err(crate::card::SessionError::CardInit)
        }
    }

    struct SpyHost {
        restored: usize,
    }

    impl Host for SpyHost {
        fn send(&mut self, event: &LibraryEvent) {
            if matches!(event, LibraryEvent::FrontlightRestored { .. }) {
                self.restored += 1;
            }
        }
        fn send_required(&mut self, event: &LibraryEvent) {
            self.send(event);
        }
        fn send_loaded(&mut self, event: &LibraryEvent) {
            self.send(event);
        }
        fn latest_reader_request_id(&self) -> u32 {
            0
        }
        fn requeue(&mut self, _command: StorageCommand) {}
        fn button_presses(&self) -> u32 {
            0
        }
        fn waiting_on_pick(&self, _request_id: u32) -> bool {
            false
        }
        fn ensure_scratch<'s>(
            &mut self,
            _slot: &'s mut Option<&'static mut ReaderCacheScratch<'static>>,
        ) -> &'s mut ReaderCacheScratch<'static> {
            unreachable!()
        }
        fn network_saved(&mut self, _ssid: WifiSsid) {}
        fn wifi_storage_result(&mut self, _confirmed: bool) {}
        fn grant_sync_loan(
            &mut self,
            _card: &mut impl Card,
            _scratch: &'static mut ReaderCacheScratch<'static>,
        ) {
        }
        fn refuse_sync_loan(&mut self) {}
    }

    #[test]
    fn explicit_frontlight_off_writes_even_without_a_loaded_saved_value() {
        let mut persist = FrontlightPersist::default();
        let mut card = FailingCard { sessions: 0 };
        // On boot, a zero/default snapshot is not a user request.
        let mut state = app_core::ReaderState::boot().persisted();
        state.frontlight_available = true;
        persist.sync_values(
            &mut card,
            state.frontlight_brightness,
            state.frontlight_warmth,
            false,
        );
        assert_eq!(card.sessions, 0);

        // In contrast, a user requesting OFF before the restore answer must
        // overwrite the old on-card nonzero record, even if saved=None.
        persist.sync_values(&mut card, 0, 0, true);
        assert_eq!(card.sessions, 1);
        assert_eq!(
            persist.pending.map(|p| (p.brightness, p.warmth)),
            Some((0, 0))
        );
    }

    #[test]
    fn frontlight_persist_retries_pending_zero_write_and_skips_stale_restore() {
        let mut persist = FrontlightPersist::default();
        let mut card = FailingCard { sessions: 0 };
        let mut state = app_core::ReaderState::boot().persisted();
        state.frontlight_available = true;
        state.frontlight_brightness = 0;
        state.frontlight_warmth = 0;

        // Initial (0, 0) with no saved or pending record avoids a card write.
        persist.sync_values(
            &mut card,
            state.frontlight_brightness,
            state.frontlight_warmth,
            false,
        );
        assert_eq!(card.sessions, 0);
        assert!(persist.pending.is_none());

        // Simulate a failed write to (0, 0) leaving saved=None and pending=(0, 0).
        persist.pending = Some(proto::nvm::FrontlightRecord {
            brightness: 0,
            warmth: 0,
        });
        persist.sync_values(
            &mut card,
            state.frontlight_brightness,
            state.frontlight_warmth,
            false,
        );
        assert_eq!(
            card.sessions, 1,
            "pending (0, 0) must be retried when requested again"
        );
        assert!(persist.pending.is_some());

        // A failing non-zero request records pending as well.
        state.frontlight_brightness = 25;
        persist.sync_values(
            &mut card,
            state.frontlight_brightness,
            state.frontlight_warmth,
            false,
        );
        assert_eq!(card.sessions, 2);
        assert_eq!(
            persist.pending.map(|r| (r.brightness, r.warmth)),
            Some((25, 0))
        );

        // Catalog refresh with pending change flushes instead of loading stale disk state.
        let mut host = SpyHost { restored: 0 };
        restore_or_flush_frontlight(&mut card, &mut host, &mut persist);
        assert_eq!(card.sessions, 3);
        assert_eq!(host.restored, 0);

        // Once saved (with nothing pending), refresh does not overwrite live state from disk.
        persist.pending = None;
        persist.saved = Some((25, 0));
        restore_or_flush_frontlight(&mut card, &mut host, &mut persist);
        assert_eq!(card.sessions, 3);
        assert_eq!(host.restored, 0);
    }

    #[test]
    fn load_chapters_emits_chapters_loaded_with_request_id_even_on_card_error() {
        struct CaptureHost {
            last_loaded: Option<LibraryEvent>,
            loaded_count: usize,
            latest_request: u32,
        }
        impl Host for CaptureHost {
            fn send(&mut self, _event: &LibraryEvent) {}
            fn send_required(&mut self, _event: &LibraryEvent) {}
            fn send_loaded(&mut self, event: &LibraryEvent) {
                self.last_loaded = Some(*event);
                self.loaded_count += 1;
            }
            fn latest_reader_request_id(&self) -> u32 {
                self.latest_request
            }
            fn requeue(&mut self, _command: StorageCommand) {}
            fn button_presses(&self) -> u32 {
                0
            }
            fn waiting_on_pick(&self, _request_id: u32) -> bool {
                false
            }
            fn ensure_scratch<'s>(
                &mut self,
                _slot: &'s mut Option<&'static mut ReaderCacheScratch<'static>>,
            ) -> &'s mut ReaderCacheScratch<'static> {
                unreachable!()
            }
            fn network_saved(&mut self, _ssid: WifiSsid) {}
            fn wifi_storage_result(&mut self, _confirmed: bool) {}
            fn grant_sync_loan(
                &mut self,
                _card: &mut impl Card,
                _scratch: &'static mut ReaderCacheScratch<'static>,
            ) {
            }
            fn refuse_sync_loan(&mut self) {}
        }

        let mut card = FailingCard { sessions: 0 };
        let mut host = CaptureHost {
            last_loaded: None,
            loaded_count: 0,
            latest_request: 77,
        };
        let mut sd_library = ReaderStore::new();
        let mut font_metrics = crate::custom_font::MetricCache::new();
        let mut scratch = None;
        let mut sync_session = SyncSession::Idle;
        let mut pending_progress = None;
        let mut pending_progress_global_only = false;
        let mut pending_settings = None;
        let mut last_progress_write = None;
        let mut state_restored = StateRestore::Pending;
        let mut background_build = None;
        let mut pending_place = None;
        let mut catalog_refresh = CatalogRefresh::default();
        let mut reading_reload_owed = ReadingReload::None;
        let mut pending_rescan = None;
        let mut frontlight = FrontlightPersist::default();
        let book_id = app_core::ReaderSource::sd(0).book_id();

        handle_storage_command(
            StorageCommand::LoadChapters {
                request_id: 77,
                book_id,
                index: 0,
                catalog_epoch: None,
            },
            &mut card,
            &mut host,
            &mut sd_library,
            &mut font_metrics,
            &mut scratch,
            &mut sync_session,
            &mut pending_progress,
            &mut pending_progress_global_only,
            &mut pending_settings,
            &mut last_progress_write,
            &mut state_restored,
            &mut background_build,
            &mut pending_place,
            &mut catalog_refresh,
            &mut reading_reload_owed,
            true,
            &mut pending_rescan,
            &mut frontlight,
            &mut None,
        );

        assert_eq!(host.loaded_count, 1);
        assert!(matches!(
            host.last_loaded,
            Some(LibraryEvent::ChaptersLoaded {
                request_id: 77,
                book_id: ev_book,
                ..
            }) if ev_book == book_id
        ));

        // Sync-session refusal of the active LoadChapters still emits matching ChaptersLoaded,
        // whereas superseded requests emit nothing.
        host.last_loaded = None;
        host.latest_request = 88;
        sync_session = SyncSession::Loaned;
        handle_storage_command(
            StorageCommand::LoadChapters {
                request_id: 77,
                book_id,
                index: 0,
                catalog_epoch: None,
            },
            &mut card,
            &mut host,
            &mut sd_library,
            &mut font_metrics,
            &mut scratch,
            &mut sync_session,
            &mut pending_progress,
            &mut pending_progress_global_only,
            &mut pending_settings,
            &mut last_progress_write,
            &mut state_restored,
            &mut background_build,
            &mut pending_place,
            &mut catalog_refresh,
            &mut reading_reload_owed,
            true,
            &mut pending_rescan,
            &mut frontlight,
            &mut None,
        );
        assert_eq!(host.loaded_count, 1);
        assert!(host.last_loaded.is_none());

        handle_storage_command(
            StorageCommand::LoadChapters {
                request_id: 88,
                book_id,
                index: 0,
                catalog_epoch: None,
            },
            &mut card,
            &mut host,
            &mut sd_library,
            &mut font_metrics,
            &mut scratch,
            &mut sync_session,
            &mut pending_progress,
            &mut pending_progress_global_only,
            &mut pending_settings,
            &mut last_progress_write,
            &mut state_restored,
            &mut background_build,
            &mut pending_place,
            &mut catalog_refresh,
            &mut reading_reload_owed,
            true,
            &mut pending_rescan,
            &mut frontlight,
            &mut None,
        );
        assert_eq!(host.loaded_count, 2);
        assert!(matches!(
            host.last_loaded,
            Some(LibraryEvent::ChaptersLoaded {
                request_id: 88,
                book_id: ev_book,
                ..
            }) if ev_book == book_id
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn finish_relayout_pointer_stages_pending_progress_on_write_failure() {
        let mut task = StorageTask::default();
        let mut card = FailingCard { sessions: 0 };
        let mut sd_library = ReaderStore::new();
        let mut state = app_core::ReaderState::boot();
        state.font_size = display::font::FontSize::Large;
        let pointer = state.persisted();
        task.pending_settings = Some(pointer);

        task.finish_relayout_pointer(&mut card, &mut sd_library, None, Some(pointer), Some(5));

        assert_eq!(card.sessions, 1);
        assert!(task.pending_settings.is_none());
        let mut expected_state = pointer;
        expected_state.screen = 5;
        let expected = record_for_persisted(&sd_library, expected_state);
        assert_eq!(task.pending_progress, Some(expected));
        assert!(task.pending_progress_global_only);
        assert!(!task.flush_pending_progress(&mut card, &mut sd_library));
        assert_eq!(card.sessions, 2);
        assert_eq!(task.pending_progress, Some(expected));
        assert!(task.pending_progress_global_only);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn close_out_held_page_flushes_global_only_retry_and_refuses_on_failure() {
        let mut card = FailingCard { sessions: 0 };
        let sd_library = ReaderStore::new();
        let mut state = app_core::ReaderState::boot();
        state.font_size = display::font::FontSize::Large;
        state.page = 7;
        let pointer = state.persisted();
        let record = record_for_persisted(&sd_library, pointer);
        let mut pending_progress = Some(record);
        let mut global_only = true;
        let mut last_progress_write = None;
        let mut pending_place = Some(PendingPlace {
            hold: app_core::storage_loop::PlaceHold::new(pointer.book_id, 7),
            index: 0,
            source_identity: (0, 0),
            place: book_build::SavedPlace::Place {
                anchor: proto::anchor::ContentAnchor::at(0, 0),
                exact: false,
                progression: None,
            },
            refusals: 0,
            stopped: true,
            paused_away: false,
            chosen: false,
            awaiting_landing: false,
            fallback_hold: false,
            relayout_request_id: None,
            resolved_page: None,
            rebind_owed: false,
            canceled_relayout: false,
            deferred_pointer: None,
            rollback_layout: None,
        });

        let ok = close_out_departing_book_with_mode(
            &mut card,
            &sd_library,
            &mut pending_progress,
            &mut global_only,
            &mut last_progress_write,
            &mut pending_place,
            pointer,
        );
        assert!(!ok);
        assert_eq!(card.sessions, 1);
        assert_eq!(pending_progress, Some(record));
        assert!(global_only);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn unreadable_place_on_final_read_refusal_keeps_relayout_rollback_snapshot() {
        let mut ts = app_core::ReaderState::boot().type_settings();
        ts.size = display::font::FontSize::Medium;
        let rollback = (0, ts, true, 12);
        let mut pending = Some(PendingPlace {
            hold: app_core::storage_loop::PlaceHold::new(
                app_core::ReaderSource::sd(0).book_id(),
                0,
            ),
            index: 0,
            source_identity: (1, 100),
            place: book_build::SavedPlace::Place {
                anchor: proto::anchor::ContentAnchor::at(0, 0),
                exact: false,
                progression: None,
            },
            refusals: PLACE_READ_REFUSALS,
            stopped: true,
            paused_away: false,
            chosen: false,
            awaiting_landing: false,
            fallback_hold: false,
            relayout_request_id: Some(77),
            resolved_page: None,
            rebind_owed: false,
            canceled_relayout: false,
            deferred_pointer: None,
            rollback_layout: Some(rollback),
        });
        preserve_relayout_after_unreadable_place(&mut pending, true);
        assert_eq!(
            pending.as_ref().and_then(|w| w.rollback_layout),
            Some(rollback)
        );

        // Ordinary (non-relayout) unreadable place clears pending_place as before.
        preserve_relayout_after_unreadable_place(&mut pending, false);
        assert!(pending.is_none());
    }

    #[test]
    fn rebind_place_after_scan_retires_moved_wait_while_keeping_rebound_row() {
        let mut sd_library = ReaderStore::new();
        let old_id = (0x1111_2222, 100);
        let new_id = (0x3333_4444, 100);
        let root = proto::library_path::BookRoot::Library;
        let book_id = app_core::ReaderSource::sd(0).book_id();
        sd_library.set_active_entry(
            0,
            "Alpha",
            Some(root),
            "Shelf/Alpha.epub",
            old_id.1,
            old_id.0,
            None,
            None,
        );
        assert!(sd_library.adopt_active_as_reading_book(0));
        sd_library.finish_book_load(0, 0, BookLoadStatus::Ready);
        let copy = proto::identity::BookId::from_bytes([7; 16]).expect("a copy id");
        sd_library.follow_move(old_id, copy, new_id, root, "Shelf/Zeta.epub", true);
        sd_library.set_active_entry(
            2,
            "Zeta",
            Some(root),
            "Shelf/Zeta.epub",
            new_id.1,
            new_id.0,
            None,
            None,
        );
        sd_library.bind_reader_handle(2, 0);
        assert_eq!(sd_library.loaded_reader_row(book_id), Some(2));
        assert_eq!(sd_library.loaded_book_identity(book_id), Some(new_id));

        let mut pending = Some(PendingPlace {
            hold: app_core::storage_loop::PlaceHold::new(book_id, 0),
            index: 0,
            source_identity: old_id,
            place: book_build::SavedPlace::Place {
                anchor: proto::anchor::ContentAnchor::at(4, 12),
                exact: true,
                progression: None,
            },
            refusals: 0,
            stopped: false,
            paused_away: true,
            chosen: false,
            awaiting_landing: false,
            fallback_hold: false,
            relayout_request_id: None,
            resolved_page: Some(5),
            rebind_owed: true,
            #[cfg(feature = "touch-ui")]
            canceled_relayout: false,
            #[cfg(feature = "touch-ui")]
            deferred_pointer: None,
            #[cfg(feature = "touch-ui")]
            rollback_layout: None,
        });

        let event = rebind_place_after_scan(&sd_library, &mut pending, 0, true, Ok(2));
        let waiting = pending.as_ref().expect("persistence hold must remain");
        assert_eq!(waiting.index, 2);
        assert_eq!(waiting.source_identity, new_id);
        assert!(!waiting.rebind_owed);
        assert!(waiting.stopped);
        assert!(!waiting.paused_away);
        assert_eq!(waiting.resolved_page, None);
        #[cfg(feature = "touch-ui")]
        assert!(matches!(
            event,
            Some(LibraryEvent::BookOpenFailed {
                book_id: ev_book,
                catalog_mismatch: true,
                request_tag: 0,
                ..
            }) if ev_book == book_id
        ));
        #[cfg(not(feature = "touch-ui"))]
        assert!(event.is_none());
    }
}
