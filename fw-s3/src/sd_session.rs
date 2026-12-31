//! Board-neutral storage session and upload-server orchestrator.
//!
//! Operates over [`storage::card::StorageTransport`] and
//! [`fw_common::board::FrontlightControl`] so native 1-bit SDMMC (`X4 Pro`) and
//! shared-SPI storage (`Sticky`) share the same FAT volume, recovery, and
//! wireless upload state machine.

use app_core::{DisplayCommand, PowerEvent, SleepTrigger};
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use embedded_sdmmc::{BlockDevice, Directory, VolumeIdx, VolumeManager};
use esp_hal::rng::Rng;
use fw_common::board::FrontlightControl;
use fw_common::upload::{
    FileChange, Listing, Outcome, ShelfPiece, UploadBegin, UploadChunk, UploadCommand, FAILED,
};
use fw_common::{
    DISPLAY_COMMANDS, POWER_EVENTS, SHELF_PIECES, UPLOAD_BEGINS, UPLOAD_CHUNKS, UPLOAD_RESULTS,
    UPLOAD_RETURNS, UPLOAD_STOPPED, UPLOAD_STOP_REQUESTS,
};
use storage::card::{CountingDevice, NoProgress, StaticTime, StorageTransport};

/// Paints progress onto a panel during a storage session (`Rescan`).
pub(crate) trait DisplayPainter<P: ?Sized> {
    fn paint(&mut self, panel: &mut P, percent: u8);
}

pub(crate) async fn upload_session<T: StorageTransport, F: FrontlightControl>(
    transport: &mut T,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> Option<DisplayCommand> {
    fw_common::upload::set_session_state(fw_common::upload::SessionState::Active);
    fw_common::UPLOAD_SESSION_READY.signal(());
    fw_common::UPLOAD_INTERRUPTS.try_take();
    esp_println::println!("s3-upload: session enter");

    // A warm cached card handle can disappear or be swapped. Only retry the
    // volume/root acquisition, before any upload or recovery writes begin.
    let was_warm = transport.is_warm();
    let mut attempt = open_upload_session(transport, frontlight, frontlight_tracker).await;
    transport.release_device();
    if was_warm && matches!(attempt, UploadSessionAttempt::OpenFailed) {
        esp_println::println!("s3-upload: warm volume/root failed, cold retry");
        transport.invalidate_card();
        attempt = open_upload_session(transport, frontlight, frontlight_tracker).await;
        transport.release_device();
    }
    let exit = match attempt {
        UploadSessionAttempt::Opened(exit) => exit,
        UploadSessionAttempt::OpenFailed => {
            refuse_uploads_until_exit(None, frontlight, frontlight_tracker).await
        }
    };
    finish_upload_session(exit, transport).await
}

enum UploadSessionAttempt {
    Opened(UploadSessionExit),
    OpenFailed,
}

async fn open_upload_session<T: StorageTransport, F: FrontlightControl>(
    transport: &mut T,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> UploadSessionAttempt {
    let Ok(device) = transport.acquire_device() else {
        esp_println::println!("s3-upload: card init failed");
        return UploadSessionAttempt::OpenFailed;
    };
    let card_dev = CountingDevice(device);
    let volume_mgr: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(card_dev, StaticTime, 5000);
    let Ok(volume) = volume_mgr.open_volume(VolumeIdx(0)) else {
        esp_println::println!("s3-upload: volume open failed");
        return UploadSessionAttempt::OpenFailed;
    };
    let raw_volume = volume.to_raw_volume();
    let Ok(raw_root) = volume_mgr.open_root_dir(raw_volume) else {
        esp_println::println!("s3-upload: root open failed");
        let _ = volume_mgr.close_volume(raw_volume);
        return UploadSessionAttempt::OpenFailed;
    };
    let root = Directory::new(raw_root, &volume_mgr);
    // Everything from here on changes the card, so it waits for something to
    // change. A session that is only looked at leaves the catalog in place,
    // and the next boot has no scan to run.
    let first = match next_change(&root, frontlight, frontlight_tracker).await {
        Ok(first) => first,
        Err(exit) => {
            drop(root);
            let _ = volume_mgr.close_volume(raw_volume);
            drop(volume_mgr);
            return UploadSessionAttempt::Opened(exit);
        }
    };
    let catalog_cleared = upload_store::clear_cache_file(&root, proto::cache::CATALOG_FILE);
    if !catalog_cleared {
        esp_println::println!("s3-upload: catalog snapshot could not be cleared");
    }

    let exit = {
        let opened = match upload_store::library::open_library_root(&root) {
            Ok(shelf) => Some(shelf),
            Err(err) => {
                esp_println::println!("s3-upload: shelf open err={:?}", err);
                None
            }
        };
        match opened {
            None => refuse_uploads_until_exit(Some(first), frontlight, frontlight_tracker).await,
            Some(existing) => match upload_store::reclaim::recover(&root, existing.as_ref()) {
                Err(err) => {
                    esp_println::println!("s3-upload: reclaim unfinished ({:?})", err);
                    refuse_uploads_until_exit(Some(first), frontlight, frontlight_tracker).await
                }
                Ok(_) => {
                    let books = match existing {
                        Some(books) => Some(books),
                        None => match root.make_dir_in_dir(upload_store::SHELF_DIR) {
                            Ok(()) => upload_store::library::open_library_root(&root)
                                .ok()
                                .flatten(),
                            Err(_) => None,
                        },
                    };
                    match books {
                        Some(books) => {
                            serve_uploads(
                                &root,
                                &books,
                                catalog_cleared,
                                first,
                                frontlight,
                                frontlight_tracker,
                            )
                            .await
                        }
                        None => {
                            refuse_uploads_until_exit(Some(first), frontlight, frontlight_tracker)
                                .await
                        }
                    }
                }
            },
        }
    };
    drop(root);
    let _ = volume_mgr.close_volume(raw_volume);
    drop(volume_mgr);
    UploadSessionAttempt::Opened(exit)
}

/// Wait for something to change on the card, answering reads of the book list
/// on the way. `Err` is Sleep or wireless Exit ending the session.
async fn next_change<
    D: BlockDevice,
    T: embedded_sdmmc::TimeSource,
    F: FrontlightControl,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> Result<UploadBegin, UploadSessionExit> {
    loop {
        if render_is_due() {
            return Err(close_for_render());
        }
        if let Some((b, w)) = frontlight_tracker.sync_from_live(fw_common::latest_frontlight_pwm())
        {
            frontlight.set(b, w);
        }
        match select(
            select(
                UPLOAD_BEGINS.receive(),
                select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
            ),
            fw_common::wait_frontlight_pwm_change(
                frontlight_tracker.applied_generation(),
                frontlight_tracker.is_asleep(),
            ),
        )
        .await
        {
            Either::Second(target) => {
                if let Some((b, w)) = frontlight_tracker.sync_from_live(target) {
                    frontlight.set(b, w);
                }
                continue;
            }
            Either::First(Either::First(UploadCommand::Change(begin))) => return Ok(begin),
            Either::First(Either::First(UploadCommand::File(change))) => {
                let outcome = change_file(root, change, frontlight, frontlight_tracker).await?;
                esp_println::println!("s3-upload: {:?} {:?}", change, outcome);
                UPLOAD_RESULTS.send(outcome).await;
            }
            Either::First(Either::First(UploadCommand::List {
                what,
                offset,
                buffer,
            })) => {
                let piece = match what {
                    Listing::Books => fw_common::upload::shelf_list_usable()
                        .then(|| upload_store::shelf_list::read_piece(root, offset, buffer))
                        .flatten(),
                    Listing::Font => upload_store::font_slot::read_listing(root, buffer),
                };
                SHELF_PIECES.send(ShelfPiece { buffer, piece }).await;
            }
            Either::First(Either::Second(Either::First(()))) => {
                fw_common::upload::set_session_state(fw_common::upload::SessionState::Closing);
                fw_common::UPLOAD_SESSION_READY.signal(());
                return Err(UploadSessionExit::Wireless);
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::Sleep {
                generation,
                trigger,
            }))) => {
                if trigger == SleepTrigger::Idle {
                    if fw_common::sleep_is_cancelled(generation).is_some() {
                        continue;
                    }
                    if fw_common::upload::UPLOAD_IN_FLIGHT.load(portable_atomic::Ordering::SeqCst) {
                        let seq = fw_common::note_browser_power_activity();
                        let _ = POWER_EVENTS.try_send(PowerEvent::BrowserActivity(seq));
                        if wait_for_sleep_cancellation(generation).await {
                            continue;
                        }
                    }
                }
                fw_common::upload::set_session_state(fw_common::upload::SessionState::Closing);
                fw_common::UPLOAD_SESSION_READY.signal(());
                return Err(UploadSessionExit::Sleep {
                    generation,
                    trigger,
                });
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::SetFrontlight {
                brightness,
                warmth,
            }))) => {
                if let Some((b, w)) = frontlight_tracker.reconcile_for_command(
                    brightness,
                    warmth,
                    fw_common::latest_frontlight_pwm(),
                ) {
                    frontlight.set(b, w);
                }
                continue;
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::Render(request)))) => {
                if fw_common::upload::end_for_render(request) {
                    return Err(close_for_render());
                }
                settle_undrawn_render();
                continue;
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::StageNext { .. }))) => {
                continue;
            }
        }
    }
}

async fn serve_uploads<
    D: BlockDevice,
    T: embedded_sdmmc::TimeSource,
    F: FrontlightControl,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    books: &Directory<'_, D, T, MD, MF, MV>,
    catalog_cleared: bool,
    first: UploadBegin,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> UploadSessionExit {
    if !catalog_cleared {
        esp_println::println!("s3-upload: catalog not cleared");
    } else if upload_store::reclaim::recover(root, Some(books)).is_err() {
        esp_println::println!("s3-upload: reclaim unfinished");
    } else {
        let outcome = upload_store::install::recover_installs(root, books);
        if outcome.complete {
            let _ =
                crate::hw_sha::with_sha256(|engine| upload_store::replace::recover(root, engine));
        }
    }

    let mut first = Some(first);
    loop {
        let begin = match first.take() {
            Some(begin) => begin,
            None => match next_change(root, frontlight, frontlight_tracker).await {
                Ok(begin) => begin,
                Err(exit) => return exit,
            },
        };

        let settled = catalog_cleared && storage_settled(root, books);
        let ok = if !settled {
            if !begin.delete {
                if let Err(exit) = drain_until_end(frontlight, frontlight_tracker).await {
                    return exit;
                }
            }
            false
        } else if begin.delete {
            let place = if begin.in_books {
                upload_store::reclaim::Place::Books
            } else {
                upload_store::reclaim::Place::Root
            };
            let removed = match upload_store::reclaim::reclaim_entry(
                root,
                Some(books),
                place,
                begin.name.as_str(),
            ) {
                Ok(()) => true,
                Err(error) => {
                    esp_println::println!("s3-upload: delete refused: {:?}", error);
                    fw_common::upload::shelf_list_noted(
                        upload_store::shelf_list::note_delete_failed(root, error),
                    );
                    false
                }
            };
            if removed {
                if begin.in_books {
                    upload_store::delete_upload_sidecars(root, begin.name.as_str());
                }
                fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_removed(
                    root,
                    begin.in_books,
                    begin.name.as_str(),
                ));
            }
            removed
        } else {
            match write_one_book(root, books, &begin, frontlight, frontlight_tracker).await {
                UploadWrite::Finished(landed) => {
                    if let Some(landed) = &landed {
                        fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_landed(
                            root,
                            landed,
                            begin.long_name.as_str(),
                        ));
                    }
                    landed.is_some()
                }
                UploadWrite::Interrupted(exit) => return exit,
            }
        };
        UPLOAD_RESULTS
            .send(if ok { Outcome::Done } else { FAILED })
            .await;
    }
}

fn storage_settled<
    D: BlockDevice,
    T: embedded_sdmmc::TimeSource,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    books: &Directory<'_, D, T, MD, MF, MV>,
) -> bool {
    if upload_store::reclaim::recover(root, Some(books)).is_err() {
        return false;
    }
    if !journal_is_clear(root) {
        upload_store::install::recover_installs(root, books);
        if !journal_is_clear(root) {
            return false;
        }
    }
    matches!(
        crate::hw_sha::with_sha256(|engine| upload_store::replace::recover(root, engine)),
        Ok(upload_store::replace::Recovery::Nothing | upload_store::replace::Recovery::Settled(_))
    )
}

fn journal_is_clear<
    D: BlockDevice,
    T: embedded_sdmmc::TimeSource,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(
    root: &Directory<'_, D, T, MD, MF, MV>,
) -> bool {
    matches!(
        upload_store::install::read_intent(root),
        Ok(upload_store::install::IntentState::Absent
            | upload_store::install::IntentState::Truncated)
    )
}

async fn finish_upload_session<T: StorageTransport>(
    exit: UploadSessionExit,
    transport: &mut T,
) -> Option<DisplayCommand> {
    // During the one-way memory loan the display task cannot consume the
    // app's StoreFrontlight commands. Save the newest setting after all FAT
    // handles close, and NEVER authorize reset or deep sleep if it did not
    // reach the card. A retry may be needed for a transient SD error.
    const FRONTLIGHT_SAVE_ATTEMPTS: u8 = 3;
    let mut frontlight_saved = true;
    for attempt in 0..FRONTLIGHT_SAVE_ATTEMPTS {
        let Some((brightness, warmth)) = fw_common::latest_frontlight_change() else {
            break;
        };
        let record = proto::nvm::FrontlightRecord { brightness, warmth };
        if storage::card::with_transport_session(transport, None::<&mut NoProgress>, |root, _| {
            storage::book_build::store_frontlight_in_root(root, record)
        })
        .unwrap_or(false)
        {
            // If a later Home/Settings edit landed during the write, retry
            // its value instead of acknowledging an obsolete snapshot.
            if fw_common::latest_frontlight_change() == Some((brightness, warmth)) {
                frontlight_saved = true;
                break;
            }
            frontlight_saved = false;
        } else {
            frontlight_saved = false;
        }
        esp_println::println!(
            "s3-upload: frontlight sidecar save attempt {} failed or superseded",
            attempt + 1
        );
        if attempt + 1 < FRONTLIGHT_SAVE_ATTEMPTS {
            Timer::after_millis(50).await;
        }
    }
    fw_common::UPLOAD_FRONTLIGHT_SAVE_FAILED
        .store(!frontlight_saved, portable_atomic::Ordering::Release);
    fw_common::upload::set_session_state(fw_common::upload::SessionState::Inactive);
    fw_common::UPLOAD_SESSION_READY.signal(());
    match exit {
        UploadSessionExit::Sleep {
            generation,
            trigger,
        } => {
            if UPLOAD_STOP_REQUESTS.try_receive().is_ok() {
                UPLOAD_STOPPED.send(frontlight_saved).await;
            }
            fw_common::UPLOAD_INTERRUPTS.signal(());
            if !frontlight_saved {
                // The power task is waiting for this generation's display
                // acknowledgement. Refuse sleep, as normal pending-progress
                // flush failures do, rather than stranding the power task.
                crate::tasks::display::send_display_event(&app_core::DisplayEvent::SleepFailed);
                POWER_EVENTS
                    .send(PowerEvent::DisplaySleepFailed(generation))
                    .await;
                return None;
            }
            if trigger == SleepTrigger::Idle && fw_common::sleep_is_cancelled(generation).is_some()
            {
                return None;
            }
            // We are running inside the sole DISPLAY_COMMANDS consumer. Do
            // not enqueue (which can deadlock) or evict (which can discard
            // a pending Render). Hand this sleep back to the display loop;
            // it executes after already queued commands are consumed.
            Some(DisplayCommand::Sleep {
                generation,
                trigger,
            })
        }
        UploadSessionExit::Wireless => {
            if !frontlight_saved {
                fw_common::UPLOAD_INTERRUPTS.signal(());
            }
            UPLOAD_STOPPED.send(frontlight_saved).await;
            None
        }
        UploadSessionExit::Render => {
            if UPLOAD_STOP_REQUESTS.try_receive().is_ok() {
                UPLOAD_STOPPED.send(frontlight_saved).await;
            }
            None
        }
    }
}

#[derive(Clone, Copy)]
enum UploadSessionExit {
    Sleep {
        generation: u32,
        trigger: SleepTrigger,
    },
    Wireless,
    /// The display loop has a screen to draw. The browser's next request
    /// opens a session again.
    Render,
}

enum UploadWrite {
    Finished(Option<upload_store::install::Landed>),
    Interrupted(UploadSessionExit),
}

async fn write_one_book<
    D: BlockDevice,
    T: embedded_sdmmc::TimeSource,
    F: FrontlightControl,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    books: &Directory<'_, D, T, MD, MF, MV>,
    begin: &UploadBegin,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> UploadWrite {
    let mut staged = match upload_store::install::StagedUpload::begin(
        root,
        books,
        begin.long_name.as_str(),
        begin.legacy.clone(),
    ) {
        Ok(staged) => staged,
        Err(err) => {
            esp_println::println!("s3-upload: stage err={:?}", err);
            return match drain_until_end(frontlight, frontlight_tracker).await {
                Ok(()) => UploadWrite::Finished(None),
                Err(exit) => UploadWrite::Interrupted(exit),
            };
        }
    };
    let mut failed = false;
    let mut aborted = false;
    loop {
        let chunk = match next_upload_chunk(frontlight, frontlight_tracker).await {
            Ok(chunk) => chunk,
            Err(exit) => {
                staged.abandon(root);
                return UploadWrite::Interrupted(exit);
            }
        };
        if !failed && !chunk.abort {
            if let Some(buffer) = &chunk.buffer {
                if staged
                    .write(&buffer[..chunk.len.min(buffer.len())])
                    .is_err()
                {
                    failed = true;
                }
            }
        }
        let last = chunk.last;
        aborted |= chunk.abort;
        recycle(chunk).await;
        if last || aborted {
            break;
        }
    }
    if failed || aborted {
        staged.abandon(root);
        return UploadWrite::Finished(None);
    }
    let rng = Rng::new();
    match staged.install(root, books, &mut || rng.random()) {
        Ok(Some(landed)) => UploadWrite::Finished(Some(landed)),
        Ok(None) => {
            fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_install_failed(
                root, None,
            ));
            UploadWrite::Finished(None)
        }
        Err(err) => {
            esp_println::println!("s3-upload: install '{}' err={:?}", begin.long_name, err);
            fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_install_failed(
                root,
                Some(err),
            ));
            UploadWrite::Finished(None)
        }
    }
}

/// Make a change that is not to a book. `Err` is Sleep or wireless Exit ending
/// the session part way, which leaves what was installed in place.
async fn change_file<
    D: BlockDevice,
    T: embedded_sdmmc::TimeSource,
    F: FrontlightControl,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    change: FileChange,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> Result<Outcome, UploadSessionExit> {
    use upload_store::firmware_slot::{self, FirmwareUpload};
    use upload_store::font_slot::{self, FontUpload};
    const TARGET: firmware_slot::Target = crate::ota_update::UPLOAD_TARGET;
    match change {
        FileChange::InstallFont { len } => {
            let upload = FontUpload::begin(root, len).map_err(|e| e.reason());
            receive_file(root, upload, frontlight, frontlight_tracker).await
        }
        FileChange::RemoveFont => Ok(font_slot::remove(root).map_err(|e| e.reason()).into()),
        FileChange::StageFirmware { len } => {
            let upload = FirmwareUpload::begin(root, len, TARGET).map_err(|e| e.reason());
            let outcome = receive_file(root, upload, frontlight, frontlight_tracker).await?;
            if outcome.is_done() {
                fw_common::wifi_server::send_event(fw_common::SyncEvent::FirmwareReady(
                    firmware_slot::staged_version(root, TARGET),
                ));
            }
            Ok(outcome)
        }
        FileChange::ArmFirmware => Ok(match firmware_slot::arm(root, TARGET) {
            Ok(()) => Outcome::Done,
            Err(firmware_slot::FirmwareError::ArmUncertain) => Outcome::Uncertain,
            Err(e) => Outcome::Failed(e.reason()),
        }),
        FileChange::DiscardFirmware => Ok(firmware_slot::discard(root, TARGET)
            .map_err(|e| e.reason())
            .into()),
    }
}

/// Take a file's bytes off the channel and put them on the card.
async fn receive_file<
    D: BlockDevice,
    T: embedded_sdmmc::TimeSource,
    F: FrontlightControl,
    U: upload_store::Incoming<D, T, MD, MF, MV>,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    upload: Result<U, &'static str>,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> Result<Outcome, UploadSessionExit> {
    let mut upload = match upload {
        Ok(upload) => upload,
        Err(error) => {
            drain_until_end(frontlight, frontlight_tracker).await?;
            return Ok(Outcome::Failed(error));
        }
    };
    loop {
        let chunk = match next_upload_chunk(frontlight, frontlight_tracker).await {
            Ok(chunk) => chunk,
            Err(exit) => {
                upload.abandon();
                return Err(exit);
            }
        };
        let wrote = match &chunk.buffer {
            Some(buffer) if !chunk.abort => upload.write(&buffer[..chunk.len.min(buffer.len())]),
            _ => Ok(()),
        };
        let (last, abort) = (chunk.last, chunk.abort);
        recycle(chunk).await;
        if abort {
            upload.abandon();
            return Ok(FAILED);
        }
        if let Err(error) = wrote {
            upload.abandon();
            if !last {
                drain_until_end(frontlight, frontlight_tracker).await?;
            }
            return Ok(Outcome::Failed(error));
        }
        if last {
            return Ok(match upload.finish(root) {
                Ok(None) => Outcome::Done,
                Ok(Some(note)) => Outcome::Pending(note),
                Err(reason) => Outcome::Failed(reason),
            });
        }
    }
}

async fn drain_until_end<F: FrontlightControl>(
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> Result<(), UploadSessionExit> {
    loop {
        let chunk = next_upload_chunk(frontlight, frontlight_tracker).await?;
        let done = chunk.last || chunk.abort;
        recycle(chunk).await;
        if done {
            return Ok(());
        }
    }
}

async fn wait_for_sleep_cancellation(generation: u32) -> bool {
    if fw_common::sleep_is_cancelled(generation).is_some() {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match select(fw_common::DISPLAY_RESUME.wait(), Timer::at(deadline)).await {
            Either::First(()) => {
                if fw_common::sleep_is_cancelled(generation).is_some() {
                    return true;
                }
            }
            Either::Second(_) => return false,
        }
    }
}

async fn next_upload_chunk<F: FrontlightControl>(
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> Result<UploadChunk, UploadSessionExit> {
    loop {
        if let Some((b, w)) = frontlight_tracker.sync_from_live(fw_common::latest_frontlight_pwm())
        {
            frontlight.set(b, w);
        }
        match select(
            select(
                UPLOAD_CHUNKS.receive(),
                select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
            ),
            fw_common::wait_frontlight_pwm_change(
                frontlight_tracker.applied_generation(),
                frontlight_tracker.is_asleep(),
            ),
        )
        .await
        {
            Either::Second(target) => {
                if let Some((b, w)) = frontlight_tracker.sync_from_live(target) {
                    frontlight.set(b, w);
                }
            }
            Either::First(Either::First(chunk)) => return Ok(chunk),
            Either::First(Either::Second(Either::First(()))) => {
                fw_common::upload::set_session_state(fw_common::upload::SessionState::Closing);
                fw_common::UPLOAD_SESSION_READY.signal(());
                return Err(UploadSessionExit::Wireless);
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::Sleep {
                generation,
                trigger,
            }))) => {
                if trigger == SleepTrigger::Idle {
                    if fw_common::sleep_is_cancelled(generation).is_some() {
                        continue;
                    }
                    let seq = fw_common::note_browser_power_activity();
                    let _ = POWER_EVENTS.try_send(PowerEvent::BrowserActivity(seq));
                    if wait_for_sleep_cancellation(generation).await {
                        continue;
                    }
                }
                fw_common::upload::set_session_state(fw_common::upload::SessionState::Closing);
                fw_common::UPLOAD_SESSION_READY.signal(());
                return Err(UploadSessionExit::Sleep {
                    generation,
                    trigger,
                });
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::SetFrontlight {
                brightness,
                warmth,
            }))) => {
                if let Some((b, w)) = frontlight_tracker.reconcile_for_command(
                    brightness,
                    warmth,
                    fw_common::latest_frontlight_pwm(),
                ) {
                    frontlight.set(b, w);
                }
            }
            // Keep the screen and draw it when the transfer is over.
            Either::First(Either::Second(Either::Second(DisplayCommand::Render(request)))) => {
                fw_common::upload::owe_render(&request);
                settle_undrawn_render();
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::StageNext { .. }))) => {}
        }
    }
}

/// Whether a screen kept from a transfer can be drawn now. A request that is
/// already waiting goes first.
fn render_is_due() -> bool {
    fw_common::upload::render_is_owed() && UPLOAD_BEGINS.is_empty()
}

/// End the session so the display loop can draw. Nothing may be awaited
/// between finding no request waiting and this, or one could be stranded.
fn close_for_render() -> UploadSessionExit {
    fw_common::upload::set_session_state(fw_common::upload::SessionState::Closing);
    fw_common::UPLOAD_SESSION_READY.signal(());
    UploadSessionExit::Render
}

/// The app sends no further render until the last is answered for.
fn settle_undrawn_render() {
    crate::tasks::display::send_display_event(&app_core::DisplayEvent::Settled {
        chapter_cursor: None,
        firmware_prompt: None,
    });
}

async fn recycle(chunk: UploadChunk) {
    if let Some(buffer) = chunk.buffer {
        UPLOAD_RETURNS.send(buffer).await;
    }
}

async fn refuse_uploads_until_exit<F: FrontlightControl>(
    first: Option<UploadBegin>,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> UploadSessionExit {
    if let Some(begin) = first {
        if let Err(exit) = refuse_change(&begin, frontlight, frontlight_tracker).await {
            return exit;
        }
    }
    loop {
        if render_is_due() {
            return close_for_render();
        }
        if let Some((b, w)) = frontlight_tracker.sync_from_live(fw_common::latest_frontlight_pwm())
        {
            frontlight.set(b, w);
        }
        match select(
            select(
                UPLOAD_BEGINS.receive(),
                select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
            ),
            fw_common::wait_frontlight_pwm_change(
                frontlight_tracker.applied_generation(),
                frontlight_tracker.is_asleep(),
            ),
        )
        .await
        {
            Either::Second(target) => {
                if let Some((b, w)) = frontlight_tracker.sync_from_live(target) {
                    frontlight.set(b, w);
                }
            }
            Either::First(Either::First(UploadCommand::Change(begin))) => {
                if let Err(exit) = refuse_change(&begin, frontlight, frontlight_tracker).await {
                    return exit;
                }
            }
            Either::First(Either::First(UploadCommand::File(change))) => {
                if change.has_body() {
                    if let Err(exit) = drain_until_end(frontlight, frontlight_tracker).await {
                        return exit;
                    }
                }
                UPLOAD_RESULTS.send(FAILED).await;
            }
            Either::First(Either::First(UploadCommand::List { buffer, .. })) => {
                SHELF_PIECES
                    .send(ShelfPiece {
                        buffer,
                        piece: None,
                    })
                    .await;
            }
            Either::First(Either::Second(Either::First(()))) => {
                fw_common::upload::set_session_state(fw_common::upload::SessionState::Closing);
                fw_common::UPLOAD_SESSION_READY.signal(());
                return UploadSessionExit::Wireless;
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::Sleep {
                generation,
                trigger,
            }))) => {
                if trigger == SleepTrigger::Idle
                    && fw_common::sleep_is_cancelled(generation).is_some()
                {
                    continue;
                }
                fw_common::upload::set_session_state(fw_common::upload::SessionState::Closing);
                fw_common::UPLOAD_SESSION_READY.signal(());
                return UploadSessionExit::Sleep {
                    generation,
                    trigger,
                };
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::SetFrontlight {
                brightness,
                warmth,
            }))) => {
                if let Some((b, w)) = frontlight_tracker.reconcile_for_command(
                    brightness,
                    warmth,
                    fw_common::latest_frontlight_pwm(),
                ) {
                    frontlight.set(b, w);
                }
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::Render(request)))) => {
                if fw_common::upload::end_for_render(request) {
                    return close_for_render();
                }
                settle_undrawn_render();
            }
            Either::First(Either::Second(Either::Second(DisplayCommand::StageNext { .. }))) => {}
        }
    }
}

/// Turn one change down, taking the body of an upload off the channel first.
async fn refuse_change<F: FrontlightControl>(
    begin: &UploadBegin,
    frontlight: &mut F,
    frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
) -> Result<(), UploadSessionExit> {
    if !begin.delete {
        drain_until_end(frontlight, frontlight_tracker).await?;
    }
    UPLOAD_RESULTS.send(FAILED).await;
    Ok(())
}
