mod support;

use std::cell::Cell;
use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::{Barrier, Mutex};

use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx, Mode};
use storage::card::{
    with_transport_session, CountingDevice, NoProgress, SessionError, SessionProgress,
    StorageTransport,
};
use storage::sd_stats;
use support::{Card as RamCard, Disk, DiskError};

/// Serializes tests that assert exact deltas on the process-global `sd_stats`
/// counters so parallel host tests cannot cross-contaminate one another.
static SD_STATS_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BusOwner {
    Panel,
    Sd,
}

struct MockSharedBus {
    owner: Rc<Cell<BusOwner>>,
    clock_hz: Rc<Cell<u32>>,
    sd_cs_low: Rc<Cell<bool>>,
    panel_paints: Rc<Cell<u32>>,
    acquire_calls: u32,
    release_calls: u32,
    invalidate_calls: u32,
    warm: bool,
    fail_acquire: bool,
    disk: Disk,
}

impl MockSharedBus {
    fn new(disk: Disk) -> Self {
        Self {
            owner: Rc::new(Cell::new(BusOwner::Panel)),
            clock_hz: Rc::new(Cell::new(16_000_000)),
            sd_cs_low: Rc::new(Cell::new(false)),
            panel_paints: Rc::new(Cell::new(0)),
            acquire_calls: 0,
            release_calls: 0,
            invalidate_calls: 0,
            warm: false,
            fail_acquire: false,
            disk,
        }
    }
}

struct MockSharedDevice<'a> {
    disk: &'a Disk,
    owner: &'a Cell<BusOwner>,
    clock_hz: &'a Cell<u32>,
    sd_cs_low: &'a Cell<bool>,
    panel_paints: &'a Cell<u32>,
}

impl MockSharedDevice<'_> {
    fn paint_panel_on_lent_bus(&mut self, percent: u8, painted: &mut Vec<(u8, BusOwner, u32)>) {
        // Switching to the panel must deselect SD CS and leave SD clock before
        // running panel SPI, then restore SD clock afterward.
        assert_eq!(self.owner.get(), BusOwner::Sd);
        assert!(!self.sd_cs_low.get());
        self.owner.set(BusOwner::Panel);
        self.clock_hz.set(16_000_000);
        self.panel_paints.set(self.panel_paints.get() + 1);
        painted.push((percent, self.owner.get(), self.clock_hz.get()));
        self.owner.set(BusOwner::Sd);
        self.clock_hz.set(20_000_000);
    }
}

impl BlockDevice for MockSharedDevice<'_> {
    type Error = DiskError;

    fn read(&self, blocks: &mut [Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        assert_eq!(self.owner.get(), BusOwner::Sd);
        assert_eq!(self.clock_hz.get(), 20_000_000);
        self.sd_cs_low.set(true);
        let res = self.disk.read(blocks, start_block_idx);
        self.sd_cs_low.set(false);
        res
    }

    fn write(&self, blocks: &[Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        assert_eq!(self.owner.get(), BusOwner::Sd);
        assert_eq!(self.clock_hz.get(), 20_000_000);
        self.sd_cs_low.set(true);
        let res = self.disk.write(blocks, start_block_idx);
        self.sd_cs_low.set(false);
        res
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.disk.num_blocks()
    }
}

impl StorageTransport for MockSharedBus {
    type Device<'a>
        = MockSharedDevice<'a>
    where
        Self: 'a;

    fn is_warm(&self) -> bool {
        self.warm
    }

    fn invalidate_card(&mut self) {
        self.invalidate_calls += 1;
        self.warm = false;
    }

    fn acquire_device(&mut self) -> Result<Self::Device<'_>, SessionError> {
        self.acquire_calls += 1;
        self.owner.set(BusOwner::Sd);
        self.clock_hz.set(400_000);
        if self.fail_acquire {
            return Err(SessionError::CardInit);
        }
        self.warm = true;
        self.clock_hz.set(20_000_000);
        Ok(MockSharedDevice {
            disk: &self.disk,
            owner: &self.owner,
            clock_hz: &self.clock_hz,
            sd_cs_low: &self.sd_cs_low,
            panel_paints: &self.panel_paints,
        })
    }

    fn release_device(&mut self) {
        self.release_calls += 1;
        self.sd_cs_low.set(false);
        self.owner.set(BusOwner::Panel);
        self.clock_hz.set(16_000_000);
    }
}

struct MockPanelProgress {
    now: u64,
    painted: Vec<(u8, BusOwner, u32)>,
}

impl SessionProgress<MockSharedBus> for MockPanelProgress {
    fn now_ms(&mut self) -> u64 {
        self.now
    }

    fn report(&mut self, device: &mut MockSharedDevice<'_>, percent: u8) {
        device.paint_panel_on_lent_bus(percent, &mut self.painted);
    }
}

struct MockIndependentBus {
    disk: Disk,
    warm: bool,
    fail_first_warm_read: bool,
    acquire_calls: u32,
    release_calls: u32,
    invalidate_calls: u32,
    read_calls: Rc<Cell<u32>>,
    read_blocks: Rc<Cell<u32>>,
}

impl MockIndependentBus {
    fn new(disk: Disk) -> Self {
        Self {
            disk,
            warm: false,
            fail_first_warm_read: false,
            acquire_calls: 0,
            release_calls: 0,
            invalidate_calls: 0,
            read_calls: Rc::new(Cell::new(0)),
            read_blocks: Rc::new(Cell::new(0)),
        }
    }
}

struct MockIndependentDevice<'a> {
    disk: &'a Disk,
    fail_reads: bool,
    read_calls: &'a Cell<u32>,
    read_blocks: &'a Cell<u32>,
}

impl BlockDevice for MockIndependentDevice<'_> {
    type Error = DiskError;

    fn read(&self, blocks: &mut [Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        self.read_calls.set(self.read_calls.get() + 1);
        self.read_blocks
            .set(self.read_blocks.get() + blocks.len() as u32);
        if self.fail_reads {
            return Err(DiskError);
        }
        self.disk.read(blocks, start_block_idx)
    }

    fn write(&self, blocks: &[Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        self.disk.write(blocks, start_block_idx)
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.disk.num_blocks()
    }
}

impl StorageTransport for MockIndependentBus {
    type Device<'a>
        = MockIndependentDevice<'a>
    where
        Self: 'a;

    fn is_warm(&self) -> bool {
        self.warm
    }

    fn invalidate_card(&mut self) {
        self.invalidate_calls += 1;
        self.warm = false;
    }

    fn acquire_device(&mut self) -> Result<Self::Device<'_>, SessionError> {
        self.acquire_calls += 1;
        let fail_reads = self.warm && self.fail_first_warm_read;
        self.fail_first_warm_read = false;
        self.warm = true;
        Ok(MockIndependentDevice {
            disk: &self.disk,
            fail_reads,
            read_calls: &self.read_calls,
            read_blocks: &self.read_blocks,
        })
    }

    fn release_device(&mut self) {
        self.release_calls += 1;
    }
}

storage::impl_transport_card!(
    MockIndependentCard,
    MockIndependentBus,
    MockIndependentDevice
);
storage::impl_transport_card!(MockSharedCard, MockSharedBus, MockSharedDevice);

fn read_via_generic_card<C: storage::card::Card>(card: &mut C, file: &str) -> Vec<u8> {
    card.with_root(|root| {
        let books = root.open_dir("BOOKS").expect("open BOOKS");
        let f = books
            .open_file_in_dir(file, Mode::ReadOnly)
            .expect("open file");
        let mut buf = [0u8; 32];
        let n = f.read(&mut buf).expect("read file");
        buf[..n].to_vec()
    })
    .expect("generic Card::with_root succeeds")
}

#[test]
fn independent_bus_warm_reuse_and_single_cold_retry() {
    let _stats_guard = SD_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ram = RamCard::blank();
    ram.make_short_folder("BOOKS");
    ram.put_short("BOOKS/HELLO.TXT", b"hello calendula");

    let mut bus = MockIndependentBus::new(ram.disk.clone());
    let read_calls = bus.read_calls.clone();
    let read_blocks = bus.read_blocks.clone();
    let before = sd_stats::snapshot();
    let mut closure_runs = 0u32;

    // Cold first open populates warm state and reads the file.
    let contents = MockIndependentCard::new(&mut bus)
        .with_root(|root| {
            closure_runs += 1;
            let books = root.open_dir("BOOKS").expect("open BOOKS");
            let f = books
                .open_file_in_dir("HELLO.TXT", Mode::ReadOnly)
                .expect("open HELLO.TXT");
            let mut buf = [0u8; 32];
            let n = f.read(&mut buf).expect("read HELLO.TXT");
            buf[..n].to_vec()
        })
        .expect("cold open succeeds");
    assert_eq!(contents, b"hello calendula");
    assert_eq!(closure_runs, 1);
    assert!(bus.is_warm());
    assert_eq!(bus.acquire_calls, 1);
    assert_eq!(bus.release_calls, 1);
    assert_eq!(bus.invalidate_calls, 0);

    let after = sd_stats::snapshot().since(before);
    assert!(after.read_calls > 0);
    assert!(after.read_blocks > 0);
    assert_eq!(after.read_calls, read_calls.get());
    assert_eq!(after.read_blocks, read_blocks.get());

    // Warm open that fails during volume/root open retries cold exactly once
    // and runs the user closure only after the cold open succeeds.
    bus.fail_first_warm_read = true;
    let second = MockIndependentCard::new(&mut bus)
        .with_root(|root| {
            closure_runs += 1;
            let books = root.open_dir("BOOKS").expect("open BOOKS");
            let f = books
                .open_file_in_dir("HELLO.TXT", Mode::ReadOnly)
                .expect("open HELLO.TXT");
            f.length()
        })
        .expect("cold retry succeeds");
    assert_eq!(second, b"hello calendula".len() as u32);
    assert_eq!(closure_runs, 2);
    assert!(bus.is_warm());
    assert_eq!(bus.acquire_calls, 3);
    assert_eq!(bus.release_calls, 3);
    assert_eq!(bus.invalidate_calls, 1);

    // Generic `Card` trait path also works cleanly through `impl_transport_card!`.
    assert_eq!(
        read_via_generic_card(&mut MockIndependentCard::new(&mut bus), "HELLO.TXT"),
        b"hello calendula"
    );
    assert_eq!(bus.release_calls, 4);

    // Generic `with_transport_session` also works directly across transports.
    let direct_len = with_transport_session(&mut bus, None::<&mut NoProgress>, |root, _| {
        let books = root.open_dir("BOOKS").expect("open BOOKS");
        books
            .open_file_in_dir("HELLO.TXT", Mode::ReadOnly)
            .expect("open HELLO.TXT")
            .length()
    })
    .expect("direct transport session succeeds");
    assert_eq!(direct_len, b"hello calendula".len() as u32);
    assert_eq!(bus.release_calls, 5);
}

#[test]
fn shared_bus_progress_lends_and_restores_bus_even_on_errors() {
    let _stats_guard = SD_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ram = RamCard::blank();
    ram.make_short_folder("BOOKS");
    ram.put_short("BOOKS/A.BIN", b"epub-bytes");

    let mut bus = MockSharedBus::new(ram.disk.clone());
    let mut progress = MockPanelProgress {
        now: 123,
        painted: Vec::new(),
    };

    let found = MockSharedCard::reporting(&mut bus, &mut progress)
        .with_root_reporting(|root, sink| {
            assert_eq!(sink.now_ms(), 123);
            sink.report(25);
            let books = root.open_dir("BOOKS").expect("open BOOKS");
            let exists = books.open_file_in_dir("A.BIN", Mode::ReadOnly).is_ok();
            sink.report(100);
            exists
        })
        .expect("reporting session succeeds");

    assert!(found);
    assert_eq!(
        progress.painted,
        vec![
            (25, BusOwner::Panel, 16_000_000),
            (100, BusOwner::Panel, 16_000_000),
        ]
    );
    assert_eq!(bus.owner.get(), BusOwner::Panel);
    assert_eq!(bus.clock_hz.get(), 16_000_000);
    assert!(!bus.sd_cs_low.get());
    assert_eq!(bus.release_calls, 1);

    // A CardInit failure still invokes release_device to restore panel bus
    // routing and clock.
    bus.fail_acquire = true;
    let err = MockSharedCard::new(&mut bus).with_root(|_| ()).unwrap_err();
    assert_eq!(err, SessionError::CardInit);
    assert_eq!(bus.owner.get(), BusOwner::Panel);
    assert_eq!(bus.clock_hz.get(), 16_000_000);
    assert!(!bus.sd_cs_low.get());
    // Cold retry fires once because `warm` was true from the first session.
    assert_eq!(bus.invalidate_calls, 1);
    assert_eq!(bus.release_calls, 3);
}

#[test]
fn deferred_progress_inside_iterate_dir_does_not_panic_and_flushes() {
    let _stats_guard = SD_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ram = RamCard::blank();
    ram.make_short_folder("BOOKS");
    ram.put_short("BOOKS/A.BIN", b"first");
    ram.put_short("BOOKS/B.BIN", b"second");

    let mut bus = MockSharedBus::new(ram.disk.clone());
    let paints = bus.panel_paints.clone();
    let mut progress = MockPanelProgress {
        now: 50,
        painted: Vec::new(),
    };

    MockSharedCard::reporting(&mut bus, &mut progress)
        .with_root_reporting(|root, sink| {
            let books = root.open_dir("BOOKS").expect("open BOOKS");
            let mut reported = false;
            books
                .iterate_dir(|entry| {
                    if !reported && entry.name.base_name() == b"A" {
                        reported = true;
                        sink.report(25);
                        assert_eq!(paints.get(), 0, "must defer while VolumeManager is busy");
                    }
                    ControlFlow::Continue(())
                })
                .expect("iterate_dir succeeds");
            assert!(reported);
            assert_eq!(paints.get(), 0);

            sink.flush_deferred();
            assert_eq!(paints.get(), 1);

            sink.report(75);
            assert_eq!(paints.get(), 2, "idle calls still paint immediately");

            // A second deferred update is flushed automatically at session end.
            let mut second_reported = false;
            books
                .iterate_dir(|entry| {
                    if !second_reported && entry.name.base_name() == b"B" {
                        second_reported = true;
                        sink.report(90);
                    }
                    ControlFlow::Continue(())
                })
                .expect("second iterate_dir succeeds");
            assert!(second_reported);
            assert_eq!(paints.get(), 2);
        })
        .expect("reporting session succeeds");

    assert_eq!(
        progress.painted,
        vec![
            (25, BusOwner::Panel, 16_000_000),
            (75, BusOwner::Panel, 16_000_000),
            (90, BusOwner::Panel, 16_000_000),
        ]
    );
    assert_eq!(bus.owner.get(), BusOwner::Panel);
    assert_eq!(bus.clock_hz.get(), 16_000_000);
    assert_eq!(bus.release_calls, 1);
}

#[test]
fn shared_bus_releases_transport_when_callback_unwinds() {
    let _stats_guard = SD_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ram = RamCard::blank();
    let mut bus = MockSharedBus::new(ram.disk.clone());

    let res = catch_unwind(AssertUnwindSafe(|| {
        let _ = MockSharedCard::new(&mut bus).with_root(|_| -> () {
            panic!("simulated callback unwind");
        });
    }));

    let err = res.expect_err("callback panic must unwind");
    let msg = err
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| err.downcast_ref::<String>().map(String::as_str));
    assert_eq!(msg, Some("simulated callback unwind"));
    assert_eq!(bus.owner.get(), BusOwner::Panel);
    assert_eq!(bus.clock_hz.get(), 16_000_000);
    assert!(!bus.sd_cs_low.get());
    assert_eq!(bus.release_calls, 1);
}

#[test]
fn counting_device_preserves_totals_across_concurrent_threads() {
    struct NoopBlockDevice;

    impl BlockDevice for NoopBlockDevice {
        type Error = DiskError;

        fn read(
            &self,
            _blocks: &mut [Block],
            _start_block_idx: BlockIdx,
        ) -> Result<(), Self::Error> {
            Ok(())
        }

        fn write(&self, _blocks: &[Block], _start_block_idx: BlockIdx) -> Result<(), Self::Error> {
            Ok(())
        }

        fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
            Ok(BlockCount(16))
        }
    }

    let _stats_guard = SD_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    const THREADS: u32 = 4;
    const ITERS: u32 = 4000;

    let barrier = Barrier::new(THREADS as usize);
    let before = sd_stats::snapshot();

    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                let dev = CountingDevice(NoopBlockDevice);
                let mut two_blocks = [Block::new(), Block::new()];
                barrier.wait();
                for _ in 0..ITERS {
                    dev.read(&mut two_blocks, BlockIdx(0))
                        .expect("noop read succeeds");
                }
            });
        }
    });

    let after = sd_stats::snapshot().since(before);
    assert_eq!(after.read_calls, THREADS * ITERS);
    assert_eq!(after.read_blocks, THREADS * ITERS * 2);
}
