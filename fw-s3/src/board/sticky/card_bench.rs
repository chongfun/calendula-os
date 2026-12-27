//! Card timings for the `storage-cache` bench scenario. They are taken once,
//! after the first frame has settled and before the scenario opens a book.

use core::task::Waker;

use display::epd::RefreshMode;
use display::fb::Framebuffer;
use embassy_time::Instant;
use embedded_sdmmc::{Block, BlockDevice, BlockIdx, Mode};
use static_cell::ConstStaticCell;
use storage::card::{SessionError, StorageTransport};
use storage::shared_spi::{SharedSpi, IDENTIFY_HZ};

use super::media::{StickyBus, StickyCard, StickyCardBus};
use super::panel::PanelError;

/// The file is written under the first of these names that the card does not
/// have, so nothing of the owner's is replaced or deleted.
const FILES: [&str; 4] = [
    "CARDTST0.TMP",
    "CARDTST1.TMP",
    "CARDTST2.TMP",
    "CARDTST3.TMP",
];
const CHUNK_BYTES: usize = 8 * Block::LEN;
const CHUNKS: usize = 64;
const FILE_KB: u64 = (CHUNKS * CHUNK_BYTES / 1024) as u64;
/// The raw reads start here, 16 MB in, where partitions usually begin.
const RAW_START: u32 = 32_768;
const LOANS: usize = 4;
/// Below this the card works but something is badly wrong with the bus.
const SLOWEST_READ_KB_S: u64 = 100;

static CHUNK: ConstStaticCell<[u8; CHUNK_BYTES]> = ConstStaticCell::new([0; CHUNK_BYTES]);

/// Whether this build is for this scenario.
pub fn selected() -> bool {
    option_env!("BENCH_SCENARIO") == Some("storage-cache")
}

#[expect(dead_code, reason = "The fields are only read by the derived Debug.")]
#[derive(Debug)]
enum Failure {
    Session(SessionError),
    Panel(PanelError),
    /// Two reads of the same blocks came back different.
    Unequal,
    /// The panel was sent nothing, so the loan tested nothing.
    NoRefresh,
    NoFreeName,
    Create,
    Write,
    Read,
    Mismatch {
        chunk: usize,
    },
    Delete,
}

struct Timings {
    write_ms: u64,
    reads: Reads,
}

struct Reads {
    /// One command for each block.
    single_ms: u64,
    /// One command for each eight blocks.
    multi_ms: u64,
}

impl Reads {
    fn fast_enough(&self) -> bool {
        rate(self.multi_ms) >= SLOWEST_READ_KB_S
    }
}

fn rate(ms: u64) -> u64 {
    FILE_KB * 1000 / ms.max(1)
}

/// Time the card, and return whether all of it worked. Only the last part needs
/// a FAT volume. `shown` is on the glass, and stays there.
pub fn time_card(bus: &mut StickyCardBus, shown: &Framebuffer, waker: &Waker) -> bool {
    let chunk = CHUNK.take();
    report_init(bus)
        && report_raw_reads(bus, chunk)
        && report_loans(bus, chunk, shown, waker)
        && report_file(bus, chunk)
}

fn report_file(bus: &mut StickyCardBus, chunk: &mut [u8; CHUNK_BYTES]) -> bool {
    let timings = StickyCard::new(bus)
        .with_root(|root| {
            let name = FILES
                .into_iter()
                .find(|name| {
                    matches!(
                        root.find_directory_entry(*name),
                        Err(embedded_sdmmc::Error::NotFound)
                    )
                })
                .ok_or(Failure::NoFreeName)?;
            let result = time_file(root, name, chunk);
            if matches!(result, Err(Failure::Create)) {
                return result;
            }
            let deleted = root.delete_entry_in_dir(name);
            if let Err(error) = &deleted {
                // An earlier failure goes in the `file=` line, so this has its own.
                esp_println::println!("bench: sticky card left={} error={:?}", name, error);
            }
            result.and_then(|timings| match deleted {
                Ok(()) => Ok(timings),
                Err(_) => Err(Failure::Delete),
            })
        })
        .map_err(Failure::Session)
        .and_then(|result| result);
    let timings = match timings {
        Ok(timings) => timings,
        Err(failure) => {
            esp_println::println!("bench: sticky card file=failed error={:?}", failure);
            return false;
        }
    };
    let ok = timings.reads.fast_enough();
    esp_println::println!(
        "bench: sticky card file={} kb={} write_ms={} write_kb_s={} read_single_ms={} read_single_kb_s={} read_multi_ms={} read_multi_kb_s={}",
        if ok { "ok" } else { "slow" },
        FILE_KB,
        timings.write_ms,
        rate(timings.write_ms),
        timings.reads.single_ms,
        rate(timings.reads.single_ms),
        timings.reads.multi_ms,
        rate(timings.reads.multi_ms),
    );
    ok
}

/// Read the same blocks twice, one at a time and eight at a time.
fn report_raw_reads(bus: &mut StickyCardBus, chunk: &mut [u8; CHUNK_BYTES]) -> bool {
    let reads = bus
        .acquire_device()
        .map_err(Failure::Session)
        .and_then(|card| {
            let mut pass = |blocks_per_read: usize| -> Result<(u64, u32), Failure> {
                let mut read_us = 0;
                let mut sum = 0;
                for index in 0..CHUNKS {
                    let first = RAW_START + (index * CHUNK_BYTES / Block::LEN) as u32;
                    let blocks = whole_blocks(chunk);
                    let start = Instant::now();
                    for (at, run) in blocks.chunks_mut(blocks_per_read).enumerate() {
                        card.read(run, BlockIdx(first + (at * blocks_per_read) as u32))
                            .map_err(|_| Failure::Read)?;
                    }
                    read_us += start.elapsed().as_micros();
                    sum = checksum(sum, chunk);
                }
                Ok((read_us / 1000, sum))
            };
            let (single_ms, single_sum) = pass(1)?;
            let (multi_ms, multi_sum) = pass(CHUNK_BYTES / Block::LEN)?;
            if single_sum != multi_sum {
                return Err(Failure::Unequal);
            }
            Ok(Reads {
                single_ms,
                multi_ms,
            })
        });
    bus.release_device();
    match reads {
        Ok(reads) => {
            let ok = reads.fast_enough();
            esp_println::println!(
                "bench: sticky card raw={} kb={} read_single_ms={} read_single_kb_s={} read_multi_ms={} read_multi_kb_s={}",
                if ok { "ok" } else { "slow" },
                FILE_KB,
                reads.single_ms,
                rate(reads.single_ms),
                reads.multi_ms,
                rate(reads.multi_ms),
            );
            ok
        }
        Err(failure) => {
            esp_println::println!("bench: sticky card raw=failed error={:?}", failure);
            false
        }
    }
}

/// Refresh the panel between reads of one session, as a rescan's progress does.
fn report_loans(
    bus: &mut StickyCardBus,
    chunk: &mut [u8; CHUNK_BYTES],
    shown: &Framebuffer,
    waker: &Waker,
) -> bool {
    let start = Instant::now();
    let loans = bus
        .acquire_device()
        .map_err(Failure::Session)
        .and_then(|mut card| {
            let mut slowest_busy_ms = 0;
            for _ in 0..LOANS {
                card.read(whole_blocks(chunk), BlockIdx(RAW_START))
                    .map_err(|_| Failure::Read)?;
                let before = checksum(0, chunk);
                let settled = card
                    .lend_panel(|bus| {
                        let refresh =
                            bus.panel_mut()
                                .refresh(shown, shown, RefreshMode::Fast, false);
                        fw_common::poll_to_completion(refresh, waker)
                    })
                    .map_err(Failure::Panel)?;
                // A board without a known controller drops the frame.
                if settled.busy_ms == 0 {
                    return Err(Failure::NoRefresh);
                }
                slowest_busy_ms = settled.busy_ms.max(slowest_busy_ms);
                card.read(whole_blocks(chunk), BlockIdx(RAW_START))
                    .map_err(|_| Failure::Read)?;
                if checksum(0, chunk) != before {
                    return Err(Failure::Unequal);
                }
            }
            Ok(slowest_busy_ms)
        });
    bus.release_device();
    match loans {
        Ok(busy_ms) => esp_println::println!(
            "bench: sticky card loans=ok refreshes={} busy_ms={} elapsed_ms={}",
            LOANS,
            busy_ms,
            start.elapsed().as_millis(),
        ),
        Err(ref failure) => {
            esp_println::println!("bench: sticky card loans=failed error={:?}", failure);
        }
    }
    loans.is_ok()
}

fn whole_blocks(chunk: &mut [u8; CHUNK_BYTES]) -> &mut [Block] {
    Block::slice_from_bytes_mut(chunk).expect("a chunk is whole blocks")
}

fn checksum(sum: u32, chunk: &[u8]) -> u32 {
    chunk.iter().fold(sum, |sum, byte| {
        sum.rotate_left(5).wrapping_add(u32::from(*byte))
    })
}

fn report_init(bus: &mut StickyCardBus) -> bool {
    bus.invalidate_card();
    let start = Instant::now();
    let card = bus.acquire_device().map(|device| {
        let init_ms = start.elapsed().as_millis();
        (init_ms, device.card_type(), device.num_blocks())
    });
    bus.release_device();
    let (init_ms, card_type, blocks) = match card {
        Ok((init_ms, Some(card_type), Ok(blocks))) => (init_ms, card_type, blocks.0),
        other => {
            esp_println::println!(
                "bench: sticky card init=failed present={} elapsed_ms={} answer={:?}",
                bus.board().card_present(),
                start.elapsed().as_millis(),
                other,
            );
            return false;
        }
    };
    esp_println::println!(
        "bench: sticky card init=ok type={:?} blocks={} mb={} init_ms={} identify_hz={} data_hz={} panel_hz={}",
        card_type,
        blocks,
        blocks / 2048,
        init_ms,
        IDENTIFY_HZ,
        <StickyBus as SharedSpi>::CARD_HZ,
        <StickyBus as SharedSpi>::PANEL_HZ,
    );
    true
}

fn time_file<D: BlockDevice>(
    root: &storage::card::Root<'_, D>,
    name: &str,
    chunk: &mut [u8; CHUNK_BYTES],
) -> Result<Timings, Failure> {
    let file = root
        .open_file_in_dir(name, Mode::ReadWriteCreate)
        .map_err(|_| Failure::Create)?;

    let mut write_us = 0;
    for index in 0..CHUNKS {
        fill(chunk, index);
        let start = Instant::now();
        file.write(chunk).map_err(|_| Failure::Write)?;
        write_us += start.elapsed().as_micros();
    }
    let start = Instant::now();
    file.flush().map_err(|_| Failure::Write)?;
    write_us += start.elapsed().as_micros();

    let mut read = |multi: bool| -> Result<u64, Failure> {
        file.seek_from_start(0).map_err(|_| Failure::Read)?;
        let mut read_us = 0;
        for index in 0..CHUNKS {
            chunk.fill(0);
            let start = Instant::now();
            let read = if multi {
                file.read_blocks(whole_blocks(chunk))
            } else {
                file.read(chunk)
            }
            .map_err(|_| Failure::Read)?;
            read_us += start.elapsed().as_micros();
            if read != CHUNK_BYTES || !matches(chunk, index) {
                return Err(Failure::Mismatch { chunk: index });
            }
        }
        Ok(read_us / 1000)
    };
    let reads = Reads {
        single_ms: read(false)?,
        multi_ms: read(true)?,
    };
    file.close().map_err(|_| Failure::Write)?;
    Ok(Timings {
        write_ms: write_us / 1000,
        reads,
    })
}

/// Each block starts with its own number, so a misplaced one is caught.
fn pattern(index: usize, at: usize) -> u8 {
    let block = (index * CHUNK_BYTES + at) / Block::LEN;
    match at % Block::LEN {
        0 => (block >> 8) as u8,
        1 => block as u8,
        rest => (block + rest) as u8,
    }
}

fn fill(chunk: &mut [u8; CHUNK_BYTES], index: usize) {
    for (at, byte) in chunk.iter_mut().enumerate() {
        *byte = pattern(index, at);
    }
}

fn matches(chunk: &[u8; CHUNK_BYTES], index: usize) -> bool {
    chunk
        .iter()
        .enumerate()
        .all(|(at, byte)| *byte == pattern(index, at))
}
