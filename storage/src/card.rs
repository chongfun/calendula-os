//! The card as the storage code sees it: a session that lends out the root
//! directory for one closure.

use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, Directory, TimeSource, Timestamp, VolumeIdx,
    VolumeManager,
};

use crate::progress::{ProgressSink, Silent};
use crate::sd_stats;

/// Why a session did not reach the root directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// The card would not initialize.
    CardInit,
    /// The volume would not open.
    Volume,
    /// The root directory would not open.
    Root,
}

/// The fixed timestamp on every directory entry, since the device keeps no
/// wall time.
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticTime;

impl TimeSource for StaticTime {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp {
            year_since_1970: 56,
            zero_indexed_month: 4,
            zero_indexed_day: 19,
            hours: 0,
            minutes: 0,
            seconds: 0,
        }
    }
}

/// The root directory of one session.
pub type Root<'a, D> = Directory<'a, D, StaticTime, 8, 8, 1>;

/// Block-level transaction counter wrapper for bench telemetry.
pub struct CountingDevice<B>(pub B);

impl<B: BlockDevice> BlockDevice for CountingDevice<B> {
    type Error = B::Error;

    fn read(&self, blocks: &mut [Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        sd_stats::bump(&sd_stats::READ_CALLS, 1);
        sd_stats::bump(&sd_stats::READ_BLOCKS, blocks.len() as u32);
        self.0.read(blocks, start_block_idx)
    }

    fn write(&self, blocks: &[Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        sd_stats::bump(&sd_stats::WRITE_CALLS, 1);
        sd_stats::bump(&sd_stats::WRITE_BLOCKS, blocks.len() as u32);
        self.0.write(blocks, start_block_idx)
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.0.num_blocks()
    }
}

/// A card the storage code can open a session on.
///
/// The firmware's session takes the card (and, on shared-SPI boards, the bus
/// from the panel) for the closure; a test's is a volume manager over a FAT
/// image in RAM. The closure cannot open a second session.
pub trait Card {
    /// The block device a session reads and writes through.
    type Device<'a>: embedded_sdmmc::BlockDevice
    where
        Self: 'a;

    /// Run `f` against the card's root directory.
    fn with_root<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, Self::Device<'a>>) -> R,
    ) -> Result<R, SessionError>;

    /// [`Card::with_root`], with somewhere for `f` to report progress. A card
    /// with nobody watching hands it [`Silent`].
    ///
    /// Reports made while the volume manager is idle (between FAT calls) are
    /// painted immediately; reports made while the manager is borrowed (such
    /// as inside `iterate_dir`) may be deferred until [`ProgressSink::flush_deferred`]
    /// or the next idle report.
    fn with_root_reporting<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, Self::Device<'a>>, &mut dyn ProgressSink) -> R,
    ) -> Result<R, SessionError> {
        self.with_root(|root| f(root, &mut Silent))
    }
}

/// Board-level storage transport beneath [`impl_transport_card!`] and generic
/// upload sessions.
///
/// Abstracts both independent-bus transports (native 1-bit SDMMC) and
/// shared-bus transports (microSD sharing SPI with the panel) without
/// duplicating session retry or `VolumeManager` orchestration.
pub trait StorageTransport {
    /// Borrowed block device handle for one session.
    type Device<'a>: embedded_sdmmc::BlockDevice + 'a
    where
        Self: 'a;

    /// Whether a warm card handle is cached (enables one-shot cold retry on
    /// volume/root open failure before the caller closure runs).
    fn is_warm(&self) -> bool;

    /// Forget cached card state so the next [`Self::acquire_device`] initializes
    /// cold.
    fn invalidate_card(&mut self);

    /// Ensure card readiness and borrow a `BlockDevice` for one session.
    fn acquire_device(&mut self) -> Result<Self::Device<'_>, SessionError>;

    /// Restore bus state after `VolumeManager` and `Device` are dropped
    /// (e.g., deselect SD CS and restore panel SPI clock on shared-SPI boards).
    /// Must be idempotent and safe to call even if `acquire_device` failed.
    fn release_device(&mut self) {}
}

/// Progress hook invoked mid-session with mutable access to the active device.
///
/// Implementations require the volume manager to be idle when [`Self::report`]
/// runs so the active block device can be borrowed cleanly.
pub trait SessionProgress<T: StorageTransport> {
    /// Current monotonic timestamp in milliseconds for progress throttling.
    fn now_ms(&mut self) -> u64;

    /// Report `percent` completion while `device` is temporarily idle between
    /// FAT operations.
    fn report(&mut self, device: &mut T::Device<'_>, percent: u8);
}

/// No-op [`SessionProgress`] used by non-reporting sessions.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoProgress;

impl<T: StorageTransport> SessionProgress<T> for NoProgress {
    fn now_ms(&mut self) -> u64 {
        0
    }

    fn report(&mut self, _device: &mut T::Device<'_>, _percent: u8) {}
}

#[doc(hidden)]
pub mod __private {
    pub use embedded_sdmmc::{Directory, Error as SdmmcError, VolumeIdx, VolumeManager};

    use super::{CountingDevice, SessionError, SessionProgress, StaticTime, StorageTransport};
    use crate::progress::ProgressSink;

    pub struct LentProgress<'v, 't, 'p, T: StorageTransport + 't, P: SessionProgress<T>> {
        volume_mgr: &'v VolumeManager<CountingDevice<T::Device<'t>>, StaticTime, 8, 8, 1>,
        progress: &'p mut P,
        deferred: Option<u8>,
    }

    impl<'v, 't, 'p, T: StorageTransport + 't, P: SessionProgress<T>> LentProgress<'v, 't, 'p, T, P> {
        pub fn new(
            volume_mgr: &'v VolumeManager<CountingDevice<T::Device<'t>>, StaticTime, 8, 8, 1>,
            progress: &'p mut P,
        ) -> Self {
            Self {
                volume_mgr,
                progress,
                deferred: None,
            }
        }

        /// Probe without panicking whether `volume_mgr` is currently borrowed
        /// (for example inside `iterate_dir`).
        fn is_manager_busy(&self) -> bool {
            match self.volume_mgr.open_raw_volume(VolumeIdx(0)) {
                Err(SdmmcError::LockError) => true,
                Ok(vol) => {
                    let _ = self.volume_mgr.close_volume(vol);
                    false
                }
                Err(_) => false,
            }
        }
    }

    impl<'t, T: StorageTransport + 't, P: SessionProgress<T>> ProgressSink
        for LentProgress<'_, 't, '_, T, P>
    {
        fn now_ms(&mut self) -> u64 {
            self.progress.now_ms()
        }

        fn report(&mut self, percent: u8) {
            if self.is_manager_busy() {
                self.deferred = Some(percent);
                return;
            }
            self.deferred = None;
            let progress = &mut *self.progress;
            self.volume_mgr
                .device(|counting| progress.report(&mut counting.0, percent));
        }

        fn flush_deferred(&mut self) {
            let Some(percent) = self.deferred else {
                return;
            };
            if self.is_manager_busy() {
                return;
            }
            self.deferred = None;
            let progress = &mut *self.progress;
            self.volume_mgr
                .device(|counting| progress.report(&mut counting.0, percent));
        }
    }

    struct ReleaseGuard<'a, T: StorageTransport> {
        transport: &'a mut T,
    }

    impl<T: StorageTransport> Drop for ReleaseGuard<'_, T> {
        fn drop(&mut self) {
            self.transport.release_device();
        }
    }

    /// Runs `attempt` under a drop guard that invokes
    /// [`StorageTransport::release_device`] on both normal return and unwind,
    /// retrying cold once if a warm card handle fails before `f` is taken.
    #[inline(never)]
    pub fn run_with_retry<T, R, F>(
        transport: &mut T,
        mut attempt: impl FnMut(&mut T, &mut Option<F>) -> Result<R, SessionError>,
        f: F,
    ) -> Result<R, SessionError>
    where
        T: StorageTransport,
    {
        let mut pending = Some(f);
        let was_warm = transport.is_warm();
        let mut result = {
            let guard = ReleaseGuard { transport };
            attempt(guard.transport, &mut pending)
        };

        if was_warm && pending.is_some() && result.is_err() {
            transport.invalidate_card();
            result = {
                let guard = ReleaseGuard { transport };
                attempt(guard.transport, &mut pending)
            };
        }
        result
    }
}

/// Runs one FAT root-directory closure against `transport`, retrying cold once
/// if a warm card handle fails before `f` is entered, and always calling
/// [`StorageTransport::release_device`] after each attempt.
pub fn with_transport_session<T, P, R, F>(
    transport: &mut T,
    mut progress: Option<&mut P>,
    f: F,
) -> Result<R, SessionError>
where
    T: StorageTransport,
    P: SessionProgress<T>,
    F: for<'r, 'd> FnOnce(&Root<'r, CountingDevice<T::Device<'d>>>, &mut dyn ProgressSink) -> R,
{
    __private::run_with_retry(
        transport,
        |t, pending| run_transport_session_once(t, progress.as_deref_mut(), pending),
        f,
    )
}

#[inline(never)]
fn run_transport_session_once<T, P, R, F>(
    transport: &mut T,
    progress: Option<&mut P>,
    f: &mut Option<F>,
) -> Result<R, SessionError>
where
    T: StorageTransport,
    P: SessionProgress<T>,
    F: for<'r, 'd> FnOnce(&Root<'r, CountingDevice<T::Device<'d>>>, &mut dyn ProgressSink) -> R,
{
    let device = transport.acquire_device()?;
    let card_dev = CountingDevice(device);
    let volume_mgr: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(card_dev, StaticTime, 5000);
    let result = match volume_mgr.open_volume(VolumeIdx(0)) {
        Ok(volume) => {
            let raw_volume = volume.to_raw_volume();
            if let Ok(raw_root) = volume_mgr.open_root_dir(raw_volume) {
                let root = Directory::new(raw_root, &volume_mgr);
                let callback = f.take().expect("session callback present");
                let value = match progress {
                    Some(progress) => {
                        let mut lent = __private::LentProgress::new(&volume_mgr, progress);
                        let value = callback(&root, &mut lent);
                        lent.flush_deferred();
                        value
                    }
                    None => callback(&root, &mut Silent),
                };
                drop(root);
                let _ = volume_mgr.close_volume(raw_volume);
                Ok(value)
            } else {
                let _ = volume_mgr.close_volume(raw_volume);
                Err(SessionError::Root)
            }
        }
        Err(_) => Err(SessionError::Volume),
    };
    result
}

/// Defines a concrete [`Card`] wrapper over a [`StorageTransport`] and its
/// concrete non-`Drop` `Device<'a>` type.
///
/// Using the concrete device type avoids Rust drop-check's conservative
/// borrow conflict on generic associated types when unifying `Root<'a, Self::Device<'a>>`
/// inside `Card::with_root`, while sharing the `VolumeManager`, warm-retry,
/// `release_device`, and `LentProgress` session logic.
#[macro_export]
macro_rules! impl_transport_card {
    ($vis:vis $card:ident, $transport:ty, $($device:ident)::+) => {
        $vis struct $card<'a, P = $crate::card::NoProgress> {
            transport: &'a mut $transport,
            progress: Option<&'a mut P>,
        }

        impl<'a> $card<'a, $crate::card::NoProgress> {
            #[allow(dead_code)]
            $vis fn new(transport: &'a mut $transport) -> Self {
                Self {
                    transport,
                    progress: None,
                }
            }
        }

        impl<'a, P: $crate::card::SessionProgress<$transport>> $card<'a, P> {
            #[allow(dead_code)]
            $vis fn reporting(transport: &'a mut $transport, progress: &'a mut P) -> Self {
                Self {
                    transport,
                    progress: Some(progress),
                }
            }

            #[allow(dead_code)]
            $vis fn with_root<R>(
                &mut self,
                f: impl for<'r> FnOnce(
                    &$crate::card::Root<'r, $crate::card::CountingDevice<$($device)::+<'r>>>,
                ) -> R,
            ) -> Result<R, $crate::card::SessionError> {
                Self::with_session(self.transport, None, |root, _| f(root))
            }

            #[allow(dead_code)]
            $vis fn with_root_reporting<R>(
                &mut self,
                f: impl for<'r> FnOnce(
                    &$crate::card::Root<'r, $crate::card::CountingDevice<$($device)::+<'r>>>,
                    &mut dyn $crate::progress::ProgressSink,
                ) -> R,
            ) -> Result<R, $crate::card::SessionError> {
                Self::with_session(self.transport, self.progress.as_deref_mut(), f)
            }

            #[inline(never)]
            fn with_session<R, F>(
                transport: &mut $transport,
                mut progress: Option<&mut P>,
                f: F,
            ) -> Result<R, $crate::card::SessionError>
            where
                F: for<'r> FnOnce(
                    &$crate::card::Root<'r, $crate::card::CountingDevice<$($device)::+<'r>>>,
                    &mut dyn $crate::progress::ProgressSink,
                ) -> R,
            {
                $crate::card::__private::run_with_retry(
                    transport,
                    |t, pending| Self::run_once(t, progress.as_deref_mut(), pending),
                    f,
                )
            }

            #[inline(never)]
            fn run_once<R, F>(
                transport: &mut $transport,
                progress: Option<&mut P>,
                f: &mut Option<F>,
            ) -> Result<R, $crate::card::SessionError>
            where
                F: for<'r> FnOnce(
                    &$crate::card::Root<'r, $crate::card::CountingDevice<$($device)::+<'r>>>,
                    &mut dyn $crate::progress::ProgressSink,
                ) -> R,
            {
                let device = <$transport as $crate::card::StorageTransport>::acquire_device(
                    transport,
                )?;
                let card_dev = $crate::card::CountingDevice(device);
                let volume_mgr: $crate::card::__private::VolumeManager<_, _, 8, 8, 1> =
                    $crate::card::__private::VolumeManager::new_with_limits(
                        card_dev,
                        $crate::card::StaticTime,
                        5000,
                    );
                let result = match volume_mgr.open_volume($crate::card::__private::VolumeIdx(0)) {
                    Ok(volume) => {
                        let raw_volume = volume.to_raw_volume();
                        if let Ok(raw_root) = volume_mgr.open_root_dir(raw_volume) {
                            let root =
                                $crate::card::__private::Directory::new(raw_root, &volume_mgr);
                            let callback = f.take().expect("session callback present");
                            let value = match progress {
                                Some(progress) => {
                                    let mut lent =
                                        $crate::card::__private::LentProgress::new(
                                            &volume_mgr,
                                            progress,
                                        );
                                    let value = callback(&root, &mut lent);
                                    $crate::progress::ProgressSink::flush_deferred(&mut lent);
                                    value
                                }
                                None => callback(&root, &mut $crate::progress::Silent),
                            };
                            drop(root);
                            let _ = volume_mgr.close_volume(raw_volume);
                            Ok(value)
                        } else {
                            let _ = volume_mgr.close_volume(raw_volume);
                            Err($crate::card::SessionError::Root)
                        }
                    }
                    Err(_) => Err($crate::card::SessionError::Volume),
                };
                result
            }
        }

        impl<P: $crate::card::SessionProgress<$transport>> $crate::card::Card for $card<'_, P> {
            type Device<'a>
                = $crate::card::CountingDevice<$($device)::+<'a>>
            where
                Self: 'a;

            fn with_root<R>(
                &mut self,
                f: impl for<'a> FnOnce(
                    &$crate::card::Root<'a, $crate::card::CountingDevice<$($device)::+<'a>>>,
                ) -> R,
            ) -> Result<R, $crate::card::SessionError> {
                Self::with_session(self.transport, None, |root, _| f(root))
            }

            fn with_root_reporting<R>(
                &mut self,
                f: impl for<'a> FnOnce(
                    &$crate::card::Root<'a, $crate::card::CountingDevice<$($device)::+<'a>>>,
                    &mut dyn $crate::progress::ProgressSink,
                ) -> R,
            ) -> Result<R, $crate::card::SessionError> {
                Self::with_session(self.transport, self.progress.as_deref_mut(), f)
            }
        }
    };
}
