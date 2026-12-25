//! Card sessions on a bus shared with the panel, down to the bytes on the wire.
//!
//! The SD driver runs unmodified over [`Wire`], which holds a card that speaks
//! the SPI protocol. Every byte is checked against the rules of the bus.

mod support;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{ErrorType, SpiBus};
use embedded_sdmmc::embedded_sdmmc_types::sdcard::{crc16, crc7, CardType};
use embedded_sdmmc::{Block, BlockDevice, BlockIdx, Mode, SdCard};
use storage::card::{SessionError, SessionProgress, StorageTransport};
use storage::shared_spi::{CardSpi, SharedBus, SharedSpi, SpiCard, IDENTIFY_HZ};
use support::{Card as RamCard, Disk};

const PANEL_HZ: u32 = 10_000_000;
const CARD_HZ: u32 = 20_000_000;
/// SD Physical Layer: the clock while a card identifies.
const SPEC_IDENTIFY_HZ: u32 = 400_000;
/// Clocks a card needs after power, deselected, before its first command.
const SPEC_WAKE_CLOCKS: usize = 74;

const START_BLOCK: u8 = 0xFE;
const WRITE_MULTIPLE: u8 = 0xFC;
const STOP_WRITING: u8 = 0xFD;

/// What the card does with the bytes that come next.
enum Input {
    Command,
    /// Waits for the token in front of a block, or the one that ends them.
    Token {
        block: u32,
        many: bool,
    },
    Data {
        block: u32,
        many: bool,
        bytes: Vec<u8>,
    },
}

/// A high-capacity card in SPI mode, over a disk image.
struct SdModel {
    disk: Disk,
    /// Whether a CMD0 has put it in SPI mode. Before that it answers nothing.
    spi_mode: bool,
    identified: bool,
    input: Input,
    frame: Vec<u8>,
    output: VecDeque<u8>,
    /// The next block of a multi-block read.
    streaming: Option<u32>,
    commands: Vec<u8>,
    /// Never answers, as a card with bad contacts does.
    silent: bool,
    reject_writes: bool,
    /// Clocks seen deselected at the identification clock since power.
    wake_clocks: usize,
    /// Send the next data block with a CRC that does not match it.
    corrupt_reads: bool,
}

impl SdModel {
    fn new(disk: Disk) -> Self {
        Self {
            disk,
            spi_mode: false,
            identified: false,
            input: Input::Command,
            frame: Vec::new(),
            output: VecDeque::new(),
            streaming: None,
            commands: Vec::new(),
            silent: false,
            reject_writes: false,
            wake_clocks: 0,
            corrupt_reads: false,
        }
    }

    fn queue_data(&mut self, data: &[u8]) {
        self.output.push_back(START_BLOCK);
        self.output.extend(data);
        let crc = crc16(data) ^ u16::from(self.corrupt_reads);
        self.output.extend(crc.to_be_bytes());
    }

    fn queue_block(&mut self, block: u32) {
        let mut blocks = [Block::new()];
        self.disk
            .read(&mut blocks, BlockIdx(block))
            .expect("the disk image reads");
        self.queue_data(&blocks[0].contents);
    }

    fn command(&mut self, frame: &[u8]) {
        assert_eq!(frame[5], (crc7(&frame[..5]) << 1) | 1, "command CRC");
        let arg = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
        let number = frame[0] & 0x3F;
        self.commands.push(number);
        if self.silent || (number != 0 && !self.spi_mode) {
            return;
        }
        if number == 0 && !self.spi_mode && self.wake_clocks < SPEC_WAKE_CLOCKS {
            return;
        }
        let r1 = u8::from(!self.identified);
        match number {
            0 => {
                self.spi_mode = true;
                self.identified = false;
                self.streaming = None;
                self.output = VecDeque::from([0x01]);
            }
            8 => self.output.extend([r1, 0x00, 0x00, 0x01, 0xAA]),
            41 => {
                self.identified = true;
                self.output.push_back(0x00);
            }
            58 => self.output.extend([r1, 0xC0, 0xFF, 0x80, 0x00]),
            23 | 55 | 59 => self.output.push_back(r1),
            _ if !self.identified => self.output.push_back(0x05),
            9 => {
                self.output.push_back(0x00);
                let csd = self.csd();
                self.queue_data(&csd);
            }
            12 => {
                self.streaming = None;
                self.output = VecDeque::from([0xFF, 0x00]);
            }
            13 => self.output.extend([0x00, 0x00]),
            17 => {
                self.output.push_back(0x00);
                self.queue_block(arg);
            }
            18 => {
                self.output.push_back(0x00);
                self.streaming = Some(arg);
            }
            24 | 25 => {
                self.output.push_back(0x00);
                self.input = Input::Token {
                    block: arg,
                    many: number == 25,
                };
            }
            other => panic!("the model has no CMD{other}"),
        }
    }

    /// A version 2 register with the capacity of the disk image.
    fn csd(&self) -> [u8; 16] {
        let blocks = self.disk.num_blocks().expect("the image has a size").0;
        let size = (blocks / 1024 - 1).to_be_bytes();
        let mut csd = [0u8; 16];
        csd[0] = 0x40;
        csd[7..10].copy_from_slice(&size[1..]);
        csd[15] = (crc7(&csd[..15]) << 1) | 1;
        csd
    }

    fn exchange(&mut self, sent: u8) -> u8 {
        if self.output.is_empty() {
            if let Some(block) = self.streaming {
                self.queue_block(block);
                self.streaming = Some(block + 1);
            }
        }
        let answer = self.output.pop_front().unwrap_or(0xFF);
        match core::mem::replace(&mut self.input, Input::Command) {
            Input::Command => {
                assert!(
                    !self.frame.is_empty() || sent == 0xFF || sent & 0xC0 == 0x40,
                    "the data line is low while the card is only read: {sent:#04x}"
                );
                if !self.frame.is_empty() || sent & 0xC0 == 0x40 {
                    self.frame.push(sent);
                }
                if self.frame.len() == 6 {
                    let frame = core::mem::take(&mut self.frame);
                    self.command(&frame);
                }
            }
            Input::Token { block, many } => {
                self.input = match sent {
                    START_BLOCK | WRITE_MULTIPLE => Input::Data {
                        block,
                        many,
                        bytes: Vec::new(),
                    },
                    STOP_WRITING => Input::Command,
                    _ => Input::Token { block, many },
                };
            }
            Input::Data {
                block,
                many,
                mut bytes,
            } => {
                bytes.push(sent);
                if bytes.len() < Block::LEN + 2 {
                    self.input = Input::Data { block, many, bytes };
                    return answer;
                }
                let (data, crc) = bytes.split_at(Block::LEN);
                assert_eq!(crc, crc16(data).to_be_bytes(), "block CRC");
                let mut taken = Block::new();
                taken.contents.copy_from_slice(data);
                if self.reject_writes {
                    self.output.push_back(0x0D);
                } else {
                    self.disk
                        .write(&[taken], BlockIdx(block))
                        .expect("the disk image writes");
                    // Accepted, then busy for two bytes.
                    self.output.extend([0x05, 0x00, 0x00]);
                }
                if many {
                    self.input = Input::Token {
                        block: block + 1,
                        many,
                    };
                }
            }
        }
        answer
    }
}

/// The bus, the slot, and the panel's half of the traffic.
struct Wire {
    card: SdModel,
    present: bool,
    card_selected: bool,
    panel_selected: bool,
    hz: u32,
    clocks_set: Vec<u32>,
    /// Bytes that went out for the card, selected or not.
    card_bytes: usize,
    /// How many of them went out with the slot empty.
    bytes_to_empty_slot: usize,
    /// The card leaves the slot once this many more bytes have gone out.
    pull_after: Option<usize>,
    panel_bytes: Vec<u8>,
    /// Selected since the last idle clocks, so it may still drive its data line.
    card_holds_data_line: bool,
}

impl Wire {
    fn exchange(&mut self, sent: u8) -> u8 {
        if self.panel_selected {
            assert!(!self.card_selected, "the panel and the card at once");
            assert_eq!(self.hz, PANEL_HZ, "a panel byte at the card's clock");
            self.panel_bytes.push(sent);
            return 0xFF;
        }
        self.card_bytes += 1;
        if !self.present {
            self.bytes_to_empty_slot += 1;
            return 0xFF;
        }
        if let Some(left) = self.pull_after {
            self.pull_after = left.checked_sub(1);
            if left == 0 {
                self.pull();
                return 0xFF;
            }
        }
        if !self.card_selected {
            assert_eq!(sent, 0xFF, "only idle clocks go out unselected");
            if self.hz <= SPEC_IDENTIFY_HZ {
                self.card.wake_clocks += 8;
            }
            self.card_holds_data_line = false;
            return 0xFF;
        }
        self.card_holds_data_line = true;
        assert!(self.hz <= CARD_HZ, "a card byte above the card's clock");
        let answer = self.card.exchange(sent);
        if self.card.spi_mode && !self.card.identified {
            assert!(
                self.hz <= SPEC_IDENTIFY_HZ,
                "identified above the slow clock"
            );
        }
        answer
    }

    fn pull(&mut self) {
        self.present = false;
        self.card_holds_data_line = false;
    }

    /// Put a card in. It has just been powered, so it is not in SPI mode.
    fn insert(&mut self, disk: Disk) {
        self.card = SdModel::new(disk);
        self.present = true;
    }

    fn count(&self, command: u8) -> usize {
        self.card
            .commands
            .iter()
            .filter(|&&sent| sent == command)
            .count()
    }
}

struct FakeSpi(Rc<RefCell<Wire>>);

impl ErrorType for FakeSpi {
    type Error = core::convert::Infallible;
}

impl SpiBus for FakeSpi {
    fn read(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        words.fill(0x00);
        self.transfer_in_place(words)
    }

    fn write(&mut self, words: &[u8]) -> Result<(), Self::Error> {
        self.transfer_in_place(&mut words.to_vec())
    }

    fn transfer(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), Self::Error> {
        assert_eq!(read.len(), write.len());
        read.copy_from_slice(write);
        self.transfer_in_place(read)
    }

    fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Self::Error> {
        let mut wire = self.0.borrow_mut();
        for word in words {
            *word = wire.exchange(*word);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct NoDelay;

impl DelayNs for NoDelay {
    fn delay_ns(&mut self, _ns: u32) {}
}

struct FakeBoard {
    spi: FakeSpi,
    wire: Rc<RefCell<Wire>>,
}

impl FakeBoard {
    /// Send the panel something, as a refresh does.
    fn paint(&mut self, byte: u8) {
        self.wire.borrow_mut().panel_selected = true;
        self.spi.write(&[byte]).expect("the bus writes");
        self.wire.borrow_mut().panel_selected = false;
    }
}

impl SharedSpi for FakeBoard {
    type Spi = FakeSpi;
    type Delay = NoDelay;
    const PANEL_HZ: u32 = PANEL_HZ;
    const CARD_HZ: u32 = CARD_HZ;

    fn spi_mut(&mut self) -> &mut FakeSpi {
        &mut self.spi
    }

    fn set_clock(&mut self, hz: u32) {
        let mut wire = self.wire.borrow_mut();
        assert!(!wire.card_selected && !wire.panel_selected);
        wire.hz = hz;
        wire.clocks_set.push(hz);
    }

    fn deselect_panel(&mut self) {
        self.wire.borrow_mut().panel_selected = false;
    }

    fn select_card(&mut self) {
        self.wire.borrow_mut().card_selected = true;
    }

    fn deselect_card(&mut self) {
        self.wire.borrow_mut().card_selected = false;
    }

    fn card_present(&self) -> bool {
        self.wire.borrow().present
    }

    fn delay(&self) -> NoDelay {
        NoDelay
    }

    fn mark_identified(card: &SdCard<CardSpi<'_, Self>, NoDelay>, card_type: CardType) {
        // SAFETY: the card behind the driver is a model in this process.
        unsafe { card.mark_card_as_init(card_type) };
    }
}

type FakeBus = SharedBus<FakeBoard>;
type FakeDevice<'a> = SpiCard<'a, FakeBoard>;
storage::impl_transport_card!(FakeCard, FakeBus, FakeDevice);

struct Painter;

impl SessionProgress<FakeBus> for Painter {
    fn now_ms(&mut self) -> u64 {
        0
    }

    fn report(&mut self, device: &mut FakeDevice<'_>, percent: u8) {
        device.lend_panel(|board| board.paint(percent));
    }
}

fn card_with(name: &str, bytes: &[u8]) -> RamCard {
    let card = RamCard::blank();
    card.put_short(name, bytes);
    card
}

fn bus_with(card: &RamCard) -> (FakeBus, Rc<RefCell<Wire>>) {
    let wire = Rc::new(RefCell::new(Wire {
        card: SdModel::new(card.disk.clone()),
        present: true,
        card_selected: false,
        panel_selected: false,
        hz: PANEL_HZ,
        clocks_set: Vec::new(),
        card_bytes: 0,
        bytes_to_empty_slot: 0,
        pull_after: None,
        panel_bytes: Vec::new(),
        card_holds_data_line: false,
    }));
    let board = FakeBoard {
        spi: FakeSpi(wire.clone()),
        wire: wire.clone(),
    };
    (SharedBus::new(board), wire)
}

/// The panel can be drawn on again, at its own clock.
fn assert_panel_has_the_bus(bus: &mut FakeBus, wire: &Rc<RefCell<Wire>>) {
    {
        let wire = wire.borrow();
        assert!(!wire.card_selected, "the card is still selected");
        assert_eq!(wire.hz, PANEL_HZ);
        assert!(
            !wire.card_holds_data_line,
            "no idle clocks after the session"
        );
    }
    bus.board_mut().paint(0x5A);
    assert_eq!(wire.borrow().panel_bytes.last(), Some(&0x5A));
}

fn read_file(bus: &mut FakeBus, name: &str) -> Result<Vec<u8>, SessionError> {
    FakeCard::new(bus).with_root(|root| {
        let file = root
            .open_file_in_dir(name, Mode::ReadOnly)
            .expect("open the file");
        let mut blocks = vec![Block::new(); (file.length() as usize).div_ceil(Block::LEN)];
        let read = file.read_blocks(&mut blocks).expect("read the file");
        let mut bytes: Vec<u8> = blocks.iter().flat_map(|block| block.contents).collect();
        bytes.truncate(read);
        bytes
    })
}

#[test]
fn a_session_reads_and_writes_and_hands_the_bus_back() {
    let body: Vec<u8> = (0..3000u32).map(|n| n as u8).collect();
    let card = card_with("BOOK.BIN", &body);
    let (mut bus, wire) = bus_with(&card);

    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&body[..]));
    assert_panel_has_the_bus(&mut bus, &wire);
    assert_eq!(
        wire.borrow().clocks_set,
        [IDENTIFY_HZ, CARD_HZ, PANEL_HZ],
        "identify slowly, move data at the card's clock, go back to the panel's"
    );
    assert!(wire.borrow().count(18) > 0, "a run of blocks is one read");

    // The card stays identified, so the next session does not start it over.
    FakeCard::new(&mut bus)
        .with_root(|root| {
            let file = root
                .open_file_in_dir("PLACE.BIN", Mode::ReadWriteCreate)
                .expect("create a file");
            file.write(&[7; 700]).expect("write it");
            file.close().expect("close it");
        })
        .expect("a second session");
    assert_eq!(wire.borrow().count(0), 1);
    assert_eq!(card.read("PLACE.BIN"), Some(vec![7; 700]));
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_card_identifies_at_the_slow_clock() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);

    let device = bus.acquire_device().expect("the card identifies");
    assert_eq!(device.card_type(), Some(CardType::SdhcSdxc));
    assert_eq!(
        device.num_blocks().expect("the card has a size"),
        card.disk.num_blocks().expect("the image has a size")
    );
    assert_eq!(wire.borrow().clocks_set, [IDENTIFY_HZ, CARD_HZ]);
    bus.release_device();
    bus.release_device();
    assert_eq!(wire.borrow().clocks_set, [IDENTIFY_HZ, CARD_HZ, PANEL_HZ]);
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn an_empty_slot_gets_no_traffic() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().pull();

    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    assert_eq!(wire.borrow().card_bytes, 0);
    assert!(wire.borrow().clocks_set.is_empty());
    assert_panel_has_the_bus(&mut bus, &wire);

    // The next session after a card goes in finds it.
    wire.borrow_mut().insert(card.disk.clone());
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));

    // A card pulled between sessions is not taken for the one that was there.
    wire.borrow_mut().pull();
    let before = wire.borrow().card_bytes;
    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    assert_eq!(wire.borrow().card_bytes, before);
    assert!(!bus.is_warm());
}

#[test]
fn a_pulled_card_ends_the_session() {
    let card = card_with("BOOK.BIN", &[3; 8 * 512]);
    let (mut bus, wire) = bus_with(&card);

    FakeCard::new(&mut bus)
        .with_root(|root| {
            let file = root
                .open_file_in_dir("BOOK.BIN", Mode::ReadOnly)
                .expect("open the file");
            // The card goes partway through the second block.
            wire.borrow_mut().pull_after = Some(800);
            let mut blocks = vec![Block::new(); 8];
            assert!(file.read_blocks(&mut blocks).is_err());
            let sent = wire.borrow().card_bytes;
            assert!(!wire.borrow().card_selected, "selected after the pull");

            // It comes back unidentified, so this session leaves it alone.
            wire.borrow_mut().insert(card.disk.clone());
            assert!(root.open_file_in_dir("BOOK.BIN", Mode::ReadOnly).is_err());
            let created = root.open_file_in_dir("NEW.BIN", Mode::ReadWriteCreate);
            assert!(created.is_err());
            assert_eq!(wire.borrow().card_bytes, sent);
        })
        .expect("the session had started");
    // The transfer under way when it left was one block and its CRC at most.
    assert!(wire.borrow().bytes_to_empty_slot <= Block::LEN);
    assert_panel_has_the_bus(&mut bus, &wire);
    assert!(!bus.is_warm());

    assert_eq!(
        read_file(&mut bus, "BOOK.BIN").as_deref(),
        Ok(&[3; 8 * 512][..])
    );
    assert_eq!(card.read("NEW.BIN"), None);
}

#[test]
fn a_card_that_never_answers_gives_the_bus_back() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().card.silent = true;

    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    assert_eq!(wire.borrow().clocks_set, [IDENTIFY_HZ, PANEL_HZ]);
    assert_panel_has_the_bus(&mut bus, &wire);

    // Pulling it ends the driver's wait for an answer.
    let before = wire.borrow().card_bytes;
    wire.borrow_mut().pull_after = Some(100);
    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    assert!(wire.borrow().card_bytes - before <= 110);
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_refresh_during_a_session_has_the_bus_to_itself() {
    let card = card_with("BOOK.BIN", &[9; 2048]);
    let (mut bus, wire) = bus_with(&card);

    let mut painter = Painter;
    FakeCard::reporting(&mut bus, &mut painter)
        .with_root_reporting(|root, sink| {
            let file = root
                .open_file_in_dir("BOOK.BIN", Mode::ReadOnly)
                .expect("open the file");
            let mut half = [0; 1024];
            assert_eq!(file.read(&mut half).expect("read before"), 1024);
            sink.report(50);
            assert_eq!(wire.borrow().hz, CARD_HZ);
            assert_eq!(file.read(&mut half).expect("read after"), 1024);
            assert_eq!(half, [9; 1024]);

            // The panel still paints once the card is gone.
            wire.borrow_mut().pull();
            sink.report(60);
        })
        .expect("the session runs");
    assert_eq!(wire.borrow().panel_bytes, [50, 60]);
    assert_eq!(wire.borrow().bytes_to_empty_slot, 0);
    assert_panel_has_the_bus(&mut bus, &wire);
    assert!(!bus.is_warm(), "the pull was seen when the session ended");
}

#[test]
fn a_swapped_card_is_identified_again() {
    let first = card_with("BOOK.BIN", b"first");
    let second = card_with("BOOK.BIN", b"second");
    let (mut bus, wire) = bus_with(&first);
    assert_eq!(
        read_file(&mut bus, "BOOK.BIN").as_deref(),
        Ok(&b"first"[..])
    );

    // No session runs while the slot is empty, so nothing sees the swap.
    wire.borrow_mut().insert(second.disk.clone());
    assert!(bus.is_warm());
    assert_eq!(
        read_file(&mut bus, "BOOK.BIN").as_deref(),
        Ok(&b"second"[..])
    );
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_failed_write_identifies_the_card_again() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);

    FakeCard::new(&mut bus)
        .with_root(|root| {
            wire.borrow_mut().card.reject_writes = true;
            let created = root.open_file_in_dir("NEW.BIN", Mode::ReadWriteCreate);
            assert!(created.is_err());
            wire.borrow_mut().card.reject_writes = false;
            // The card is still in the slot, so the session goes on.
            assert!(root.open_file_in_dir("BOOK.BIN", Mode::ReadOnly).is_ok());
        })
        .expect("the session had started");
    assert_panel_has_the_bus(&mut bus, &wire);
    assert!(!bus.is_warm());

    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    assert_eq!(wire.borrow().count(0), 2);
}

#[test]
fn the_identification_clock_is_the_specifications() {
    assert_eq!(IDENTIFY_HZ, SPEC_IDENTIFY_HZ);
}

#[test]
fn an_empty_slot_forgets_the_card_without_the_retry() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    assert!(bus.is_warm());
    wire.borrow_mut().pull();
    assert!(bus.acquire_device().is_err());
    bus.release_device();
    assert!(!bus.is_warm());
}

#[test]
fn a_panel_left_selected_is_deselected_before_the_card_is_used() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    // A refresh that failed partway.
    wire.borrow_mut().panel_selected = true;
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    assert!(wire.borrow().panel_bytes.is_empty());
    assert_panel_has_the_bus(&mut bus, &wire);
}

struct StuckPainter;

impl SessionProgress<FakeBus> for StuckPainter {
    fn now_ms(&mut self) -> u64 {
        0
    }

    fn report(&mut self, device: &mut FakeDevice<'_>, percent: u8) {
        device.lend_panel(|board| {
            board.paint(percent);
            // The refresh failed with the panel still selected.
            board.wire.borrow_mut().panel_selected = true;
        });
    }
}

#[test]
fn a_loan_that_leaves_the_panel_selected_still_returns_the_bus() {
    let card = card_with("BOOK.BIN", &[9; 2048]);
    let (mut bus, wire) = bus_with(&card);
    let mut painter = StuckPainter;
    FakeCard::reporting(&mut bus, &mut painter)
        .with_root_reporting(|root, sink| {
            let file = root
                .open_file_in_dir("BOOK.BIN", Mode::ReadOnly)
                .expect("open the file");
            let mut half = [0; 1024];
            sink.report(50);
            assert_eq!(file.read(&mut half).expect("read after"), 1024);
            assert_eq!(half, [9; 1024]);
        })
        .expect("the session runs");
    assert_eq!(wire.borrow().panel_bytes, [50]);
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_failed_read_identifies_the_card_again() {
    let card = card_with("BOOK.BIN", &[5; 1024]);
    let (mut bus, wire) = bus_with(&card);
    FakeCard::new(&mut bus)
        .with_root(|root| {
            let file = root
                .open_file_in_dir("BOOK.BIN", Mode::ReadOnly)
                .expect("open the file");
            wire.borrow_mut().card.corrupt_reads = true;
            let mut blocks = vec![Block::new(); 2];
            assert!(file.read_blocks(&mut blocks).is_err());
            wire.borrow_mut().card.corrupt_reads = false;
        })
        .expect("the session had started");
    assert_panel_has_the_bus(&mut bus, &wire);
    assert!(!bus.is_warm());
    assert_eq!(
        read_file(&mut bus, "BOOK.BIN").as_deref(),
        Ok(&[5; 1024][..])
    );
    assert_eq!(wire.borrow().count(0), 2);
}

#[test]
fn a_pulled_card_is_reported_as_not_found() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    let device = bus.acquire_device().expect("the card identifies");
    wire.borrow_mut().pull();
    let mut blocks = [Block::new()];
    assert!(matches!(
        device.read(&mut blocks, BlockIdx(0)),
        Err(embedded_sdmmc::SdCardError::CardNotFound)
    ));
    assert!(!wire.borrow().card_selected);
    bus.release_device();
    assert_panel_has_the_bus(&mut bus, &wire);
}
