//! A firmware image sent from the browser shelf, on its way to the boot-time
//! updater.
//!
//! The updater flashes whatever waits at the card root under this board's
//! trigger name, and asks nobody. So an image lands here instead:
//!
//! ```text
//! /READER/FIRMWARE.TMP     written, checked, and shown on the reader
//! /<trigger name>          moved there once the person holding it agrees
//! ```
//!
//! The updater does not look at the first name. An image left there by a
//! reset is replaced by the next one sent.
//!
//! A cut inside the move leaves both names on one chain. The person had
//! agreed, so the trigger stands, and [`settle`] takes the staged name off
//! before the updater can free the clusters under it.

use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use proto::cache::CACHE_ROOT_DIR;
use proto::ota::{self, FirmwareVersion, ImageSource, UploadRefusal, UPLOAD_HEAD_BYTES};

use crate::{chain, delete, open_or_make_dir, unlink, CardError, Incoming};

const STAGED: &str = "FIRMWARE.TMP";

/// What this reader runs, the name its updater looks for, and the size of its
/// app slot. The updater measures the image again against the partition the
/// reader really has.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub chip_id: u16,
    pub identity: &'static str,
    pub trigger: &'static str,
    pub max_bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareError {
    /// The card would not answer, or has no room.
    Card,
    /// Arming failed and rollback could not confirm the trigger is absent, so
    /// the next restart may still install it.
    ArmUncertain,
    /// Storage recovery has not finished, so nothing may allocate.
    Busy,
    TooLarge,
    NotFirmware,
    WrongReader,
    /// Fewer bytes than promised, or contents that do not match their hash.
    Damaged,
}

impl FirmwareError {
    /// What the browser shows beside the file.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Card => "the card could not store it",
            Self::ArmUncertain => "could not confirm the update was cancelled",
            Self::Busy => "the card is still recovering, restart the reader",
            Self::TooLarge => "too large for this reader",
            Self::NotFirmware => "not a CalendulaOS update file",
            Self::WrongReader => "not made for this reader",
            Self::Damaged => "damaged or cut short, download it again",
        }
    }
}

impl From<CardError> for FirmwareError {
    fn from(_: CardError) -> Self {
        Self::Card
    }
}

impl From<UploadRefusal> for FirmwareError {
    fn from(refusal: UploadRefusal) -> Self {
        match refusal {
            UploadRefusal::NotFirmware => Self::NotFirmware,
            UploadRefusal::WrongReader => Self::WrongReader,
        }
    }
}

type Dir<'a, D, T, const MD: usize, const MF: usize, const MV: usize> =
    Directory<'a, D, T, MD, MF, MV>;

/// An image on its way in.
pub struct FirmwareUpload<
    'a,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
    const MD: usize,
    const MF: usize,
    const MV: usize,
> {
    reader: Dir<'a, D, T, MD, MF, MV>,
    file: File<'a, D, T, MD, MF, MV>,
    target: Target,
    expected: u32,
    written: u32,
}

impl<'a, D, T, const MD: usize, const MF: usize, const MV: usize>
    FirmwareUpload<'a, D, T, MD, MF, MV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    pub fn begin(
        root: &Dir<'a, D, T, MD, MF, MV>,
        expected: u32,
        target: Target,
    ) -> Result<Self, FirmwareError> {
        if expected > target.max_bytes {
            return Err(FirmwareError::TooLarge);
        }
        crate::reclaim::settle(root).map_err(|_| FirmwareError::Busy)?;
        discard(root, target)?;
        let reader = open_or_make_dir(root, CACHE_ROOT_DIR).map_err(|()| FirmwareError::Card)?;
        let file = reader
            .open_file_in_dir(STAGED, Mode::ReadWriteCreate)
            .map_err(|_| FirmwareError::Card)?;
        Ok(Self {
            reader,
            file,
            target,
            expected,
            written: 0,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), FirmwareError> {
        // The first bytes name the reader, so a wrong file is turned away
        // before the rest of it is written. `stage` asks again.
        if let (0, Some(head)) = (self.written, bytes.first_chunk()) {
            ota::check_upload_head(head, self.target.chip_id, self.target.identity)?;
        }
        self.file.write(bytes).map_err(|_| FirmwareError::Card)?;
        self.written = self.written.saturating_add(bytes.len() as u32);
        Ok(())
    }

    pub fn abandon(self) {
        let _ = self.file.close();
        let _ = delete(&self.reader, STAGED);
    }

    /// Read the image back from the card and check all of it. A refused one
    /// is deleted.
    pub fn stage(self) -> Result<(), FirmwareError> {
        let Self {
            reader,
            file,
            target,
            expected,
            written,
        } = self;
        let checked = (|| {
            file.close().map_err(|_| FirmwareError::Card)?;
            if written != expected {
                return Err(FirmwareError::Damaged);
            }
            let file = reader
                .open_file_in_dir(STAGED, Mode::ReadOnly)
                .map_err(|_| FirmwareError::Card)?;
            read_head(&file, target)?;
            file.seek_from_start(0).map_err(|_| FirmwareError::Card)?;
            ota::validate_image_for_chip(
                &mut OpenImage(&file),
                file.length() as usize,
                Some(target.max_bytes as usize),
                target.chip_id,
            )
            .map_err(|error| match error {
                ota::ImageError::Read => FirmwareError::Card,
                _ => FirmwareError::Damaged,
            })
        })();
        if checked.is_err() {
            let _ = delete(&reader, STAGED);
        }
        checked
    }
}

impl<D, T, const MD: usize, const MF: usize, const MV: usize> Incoming<D, T, MD, MF, MV>
    for FirmwareUpload<'_, D, T, MD, MF, MV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn write(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        self.write(bytes).map_err(FirmwareError::reason)
    }

    fn abandon(self) {
        self.abandon();
    }

    fn finish(
        self,
        _root: &Dir<'_, D, T, MD, MF, MV>,
    ) -> Result<Option<&'static str>, &'static str> {
        self.stage().map(|()| None).map_err(FirmwareError::reason)
    }
}

/// The version the staged image gives itself, for the question on the screen.
pub fn staged_version<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
    target: Target,
) -> FirmwareVersion
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let reader = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let file = reader.open_file_in_dir(STAGED, Mode::ReadOnly).ok()?;
    read_head(&file, target).ok()?
}

/// Hand the staged image to the updater, which installs it at the next start.
pub fn arm<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
    target: Target,
) -> Result<(), FirmwareError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if crate::reclaim::settle(root).is_err() {
        return Err(match chain(root, target.trigger) {
            Ok(None) => FirmwareError::Busy,
            Ok(Some(_)) | Err(_) => FirmwareError::ArmUncertain,
        });
    }
    let had_trigger = settle(root, target.trigger).map_err(|_| FirmwareError::ArmUncertain)?;
    let reader = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(reader) => reader,
        Err(_) => {
            return Err(if had_trigger {
                confirm_trigger_absent(root, target.trigger)
            } else {
                FirmwareError::Card
            });
        }
    };
    match chain(&reader, STAGED) {
        Ok(Some(_)) => {}
        Ok(None) | Err(_) => {
            return Err(if had_trigger {
                confirm_trigger_absent(root, target.trigger)
            } else {
                FirmwareError::Card
            });
        }
    }
    if had_trigger && delete(root, target.trigger).is_err() {
        return Err(confirm_trigger_absent(root, target.trigger));
    }
    if reader
        .move_file_in_dir(STAGED, root, target.trigger)
        .is_ok()
    {
        return Ok(());
    }
    // Reported as not installed, so confirm the trigger is absent before
    // returning `Card`.
    Err(confirm_trigger_absent(root, target.trigger))
}

fn confirm_trigger_absent<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
    trigger: &str,
) -> FirmwareError
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match chain(root, trigger) {
        Ok(None) => FirmwareError::Card,
        Ok(Some(_)) => match unlink(root, trigger) {
            Ok(()) => FirmwareError::Card,
            Err(_) => FirmwareError::ArmUncertain,
        },
        Err(_) => FirmwareError::ArmUncertain,
    }
}

/// Take the staged name off an image that also has the trigger name. The
/// updater calls this before it opens the trigger, since the card refuses to
/// take a name off an open file. Returns whether there is a trigger, which
/// costs one lookup when there is none.
pub fn settle<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
    trigger: &str,
) -> Result<bool, FirmwareError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(armed) = chain(root, trigger)? else {
        return Ok(false);
    };
    let reader = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(reader) => reader,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(true),
        Err(_) => return Err(FirmwareError::Card),
    };
    if chain(&reader, STAGED)? == Some(armed) {
        unlink(&reader, STAGED)?;
    }
    Ok(true)
}

/// Drop the staged image, if there is one.
pub fn discard<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
    target: Target,
) -> Result<(), FirmwareError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    settle(root, target.trigger)?;
    match root.open_dir(CACHE_ROOT_DIR) {
        Ok(reader) => Ok(delete(&reader, STAGED)?),
        Err(embedded_sdmmc::Error::NotFound) => Ok(()),
        Err(_) => Err(FirmwareError::Card),
    }
}

fn read_head<D, T, const MD: usize, const MF: usize, const MV: usize>(
    file: &File<'_, D, T, MD, MF, MV>,
    target: Target,
) -> Result<FirmwareVersion, FirmwareError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut head = [0; UPLOAD_HEAD_BYTES];
    if file.length() < head.len() as u32 {
        return Err(FirmwareError::NotFirmware);
    }
    OpenImage(file)
        .read_exact(&mut head)
        .map_err(|()| FirmwareError::Card)?;
    Ok(ota::check_upload_head(
        &head,
        target.chip_id,
        target.identity,
    )?)
}

struct OpenImage<
    'f,
    'a,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
    const MD: usize,
    const MF: usize,
    const MV: usize,
>(&'f File<'a, D, T, MD, MF, MV>);

impl<D, T, const MD: usize, const MF: usize, const MV: usize> ImageSource
    for OpenImage<'_, '_, D, T, MD, MF, MV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), ()> {
        let mut done = 0;
        while done < out.len() {
            match self.0.read(&mut out[done..]) {
                Ok(0) | Err(_) => return Err(()),
                Ok(read) => done += read,
            }
        }
        Ok(())
    }
}
