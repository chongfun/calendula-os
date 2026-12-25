//! Card sessions on a bus shared with the panel, down to the bytes on the wire.
//!
//! The SD driver runs unmodified over [`Wire`], which holds a card that speaks
//! the SPI protocol. Every byte is checked against the rules of the bus.

mod support;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{ErrorKind, ErrorType, SpiBus};
use embedded_sdmmc::embedded_sdmmc_types::sdcard::{crc16, crc7, CardType};
use embedded_sdmmc::{Block, BlockDevice, BlockIdx, Mode, SdCard, SdCardError};
use storage::card::{SessionError, SessionProgress, StorageTransport};
use storage::shared_spi::{CardSpi, SharedBus, SharedSpi, SlotWatch, SpiCard, IDENTIFY_HZ};
use support::{Card as RamCard, Disk};

const PANEL_HZ: u32 = 10_000_000;
const CARD_HZ: u32 = 20_000_000;

// The SD specification's numbers, which the code under test does not supply.
const SPEC_IDENTIFY_HZ: u32 = 400_000;
/// Clocks a card has to see after power, deselected, before its first command.
const SPEC_WAKE_CLOCKS: usize = 74;
/// A card may take one second to get ready, in bytes at the slow clock.
const SPEC_READY_BYTES: usize = 50_000;

/// The most one card may cost, in bytes. That is 1.5 s at the slow clock and a
/// few bytes on either side.
const LONGEST_WAIT: usize = 75_020;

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
    /// Clocks seen deselected at the slow clock since power.
    wake_clocks: usize,
    /// Send data blocks with a CRC that does not match them.
    corrupt_reads: bool,
    /// Send only the next one that way.
    corrupt_next: bool,
    /// How many more CMD0 it lets pass.
    misses_cmd0: usize,
    /// Answers CMD8 without repeating its check pattern.
    bad_echo: bool,
    /// Bytes it takes to get ready, from the first ACMD41 on.
    ready_after: usize,
    ready_at: Option<usize>,
    clocked: usize,
    /// Bytes for which it holds the data line low and ignores what is sent.
    busy: usize,
    /// Bytes left of what it takes for a command, while still in SD mode.
    misread: usize,
    /// The test cut a write short, so a block with a bad CRC is expected.
    cut_short: bool,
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
            corrupt_next: false,
            misses_cmd0: 0,
            bad_echo: false,
            ready_after: 0,
            ready_at: None,
            clocked: 0,
            busy: 0,
            misread: 0,
            cut_short: false,
        }
    }

    fn queue_data(&mut self, data: &[u8]) {
        self.output.push_back(START_BLOCK);
        self.output.extend(data);
        let corrupt = self.corrupt_reads || core::mem::take(&mut self.corrupt_next);
        let crc = crc16(data) ^ u16::from(corrupt);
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
        if number == 0 && self.misses_cmd0 > 0 {
            self.misses_cmd0 -= 1;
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
            8 if self.bad_echo => self.output.extend([r1, 0x00, 0x00, 0x01, 0x00]),
            8 => self.output.extend([r1, 0x00, 0x00, 0x01, 0xAA]),
            41 => {
                let ready_at = *self.ready_at.get_or_insert(self.clocked + self.ready_after);
                self.identified = self.clocked >= ready_at;
                self.output.push_back(u8::from(!self.identified));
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
        self.clocked += 1;
        if self.busy > 0 {
            self.busy -= 1;
            return 0x00;
        }
        if self.misread > 0 {
            self.misread -= 1;
            return 0xFF;
        }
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
                    !self.frame.is_empty() || matches!(sent, 0x40..=0x7F | STOP_WRITING | 0xFF),
                    "the data line is low while the card is only read: {sent:#04x}"
                );
                if self.frame.is_empty() && sent == STOP_WRITING && !self.spi_mode {
                    self.misread = 5;
                }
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
                    STOP_WRITING => {
                        self.busy = 40;
                        Input::Command
                    }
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
                let intact = crc == crc16(data).to_be_bytes();
                assert!(intact || self.cut_short, "block CRC");
                let mut taken = Block::new();
                taken.contents.copy_from_slice(data);
                if !intact {
                    self.output.push_back(0x0B);
                } else if self.reject_writes {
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
    /// Set by the input task on a board, and by [`Wire::pull`] and
    /// [`Wire::seat`] here.
    watch: Rc<SlotWatch>,
    /// The switch reads empty for this much longer, with the card still in.
    bounce_us: u32,
    /// The switch bounces for this long once so many more bytes have gone out.
    bounce_after: Option<(usize, u32)>,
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
    fault: Option<Fault>,
    /// Bytes were sent and not flushed, so the peripheral may still be busy.
    unflushed: bool,
}

/// Where the SPI peripheral fails.
#[derive(Clone, Copy)]
enum Fault {
    /// In every transfer with nothing selected.
    Unselected,
    /// In every transfer to the card once this many more have gone through.
    CardAfter(usize),
}

impl Wire {
    fn fails(&mut self) -> bool {
        match &mut self.fault {
            Some(Fault::Unselected) => !self.card_selected && !self.panel_selected,
            Some(Fault::CardAfter(0)) => self.card_selected,
            Some(Fault::CardAfter(left)) => {
                *left -= usize::from(self.card_selected);
                false
            }
            None => false,
        }
    }

    /// Chip selects and the clock may change only while the bus is idle.
    fn assert_idle(&self) {
        // A session that unwinds still gives the bus back, and a second panic
        // there would abort the run and hide the first.
        assert!(
            !self.unflushed || std::thread::panicking(),
            "changed before the bus was idle"
        );
    }

    fn exchange(&mut self, sent: u8) -> u8 {
        if std::thread::panicking() {
            return 0xFF;
        }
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
                self.leave();
                return 0xFF;
            }
        }
        if let Some((left, us)) = self.bounce_after {
            self.bounce_after = left.checked_sub(1).map(|left| (left, us));
            if left == 0 {
                self.bounce_us = us;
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

    /// The card goes, and the task that polls the switch has not run since.
    fn leave(&mut self) {
        self.present = false;
        self.card_holds_data_line = false;
    }

    /// The card goes, and the polling task sees it.
    fn pull(&mut self) {
        self.leave();
        self.watch.note(false);
        self.watch.note(false);
    }

    /// Put a card in. It has just been powered, so it is not in SPI mode.
    fn push_in(&mut self, disk: Disk) {
        self.card = SdModel::new(disk);
        self.present = true;
        self.watch.note(true);
    }

    /// Put a card in, all the way.
    fn insert(&mut self, disk: Disk) {
        self.push_in(disk);
        self.seat();
    }

    fn seat(&mut self) {
        for _ in 0..20 {
            self.watch.note(true);
        }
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

#[derive(Debug)]
struct BusFault;

impl embedded_hal::spi::Error for BusFault {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Other
    }
}

impl ErrorType for FakeSpi {
    type Error = BusFault;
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
        wire.unflushed = true;
        if wire.fails() {
            return Err(BusFault);
        }
        for word in words {
            *word = wire.exchange(*word);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().unflushed = false;
        Ok(())
    }
}

/// Passes at once, and only the switch's bounces notice.
struct FakeDelay(Rc<RefCell<Wire>>);

impl DelayNs for FakeDelay {
    fn delay_ns(&mut self, ns: u32) {
        let mut wire = self.0.borrow_mut();
        wire.bounce_us = wire.bounce_us.saturating_sub(ns / 1000);
    }
}

struct FakeBoard {
    spi: FakeSpi,
    wire: Rc<RefCell<Wire>>,
    watch: Rc<SlotWatch>,
}

impl FakeBoard {
    /// Send the panel something, as a refresh does.
    fn paint(&mut self, byte: u8) {
        self.wire.borrow_mut().panel_selected = true;
        self.spi.write(&[byte]).expect("the bus writes");
        self.spi.flush().expect("the bus settles");
        self.wire.borrow_mut().panel_selected = false;
    }
}

impl SharedSpi for FakeBoard {
    type Spi = FakeSpi;
    type Delay = FakeDelay;
    const PANEL_HZ: u32 = PANEL_HZ;
    const CARD_HZ: u32 = CARD_HZ;

    fn spi_mut(&mut self) -> &mut FakeSpi {
        &mut self.spi
    }

    fn set_clock(&mut self, hz: u32) {
        let mut wire = self.wire.borrow_mut();
        let selected = wire.card_selected || wire.panel_selected;
        assert!(!selected || std::thread::panicking());
        wire.assert_idle();
        wire.hz = hz;
        wire.clocks_set.push(hz);
    }

    fn deselect_panel(&mut self) {
        self.wire.borrow_mut().panel_selected = false;
    }

    fn select_card(&mut self) {
        let mut wire = self.wire.borrow_mut();
        wire.assert_idle();
        wire.card_selected = true;
    }

    fn deselect_card(&mut self) {
        let mut wire = self.wire.borrow_mut();
        wire.assert_idle();
        wire.card_selected = false;
    }

    fn card_present(&self) -> bool {
        let wire = self.wire.borrow();
        wire.present && wire.bounce_us == 0
    }

    fn slot_watch(&self) -> &SlotWatch {
        &self.watch
    }

    fn delay(&self) -> FakeDelay {
        FakeDelay(self.wire.clone())
    }

    fn mark_identified(card: &SdCard<CardSpi<'_, Self>, FakeDelay>, card_type: CardType) {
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
    let watch = Rc::new(SlotWatch::new());
    let wire = Rc::new(RefCell::new(Wire {
        card: SdModel::new(card.disk.clone()),
        present: true,
        watch: watch.clone(),
        bounce_us: 0,
        bounce_after: None,
        card_selected: false,
        panel_selected: false,
        hz: PANEL_HZ,
        clocks_set: Vec::new(),
        card_bytes: 0,
        bytes_to_empty_slot: 0,
        pull_after: None,
        panel_bytes: Vec::new(),
        card_holds_data_line: false,
        fault: None,
        unflushed: false,
    }));
    let board = FakeBoard {
        spi: FakeSpi(wire.clone()),
        wire: wire.clone(),
        watch,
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
    assert_eq!(
        wire.borrow().clocks_set[3..],
        [IDENTIFY_HZ, CARD_HZ, PANEL_HZ]
    );
    assert_eq!(card.read("PLACE.BIN"), Some(vec![7; 700]));
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_card_identifies_at_the_slow_clock() {
    assert_eq!(IDENTIFY_HZ, SPEC_IDENTIFY_HZ);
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
fn a_card_that_never_answers_costs_one_short_wait() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().card.silent = true;

    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    assert_eq!(wire.borrow().clocks_set, [IDENTIFY_HZ, PANEL_HZ]);
    assert_eq!(wire.borrow().count(0), 3);
    let sent = wire.borrow().card_bytes;
    assert!(sent < 31_000, "{sent} bytes to a silent card");
    assert_panel_has_the_bus(&mut bus, &wire);

    // It is left alone from then on, even if it would answer now.
    wire.borrow_mut().card.silent = false;
    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    bus.invalidate_card();
    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    bus.identify_new_card();
    assert_eq!(wire.borrow().card_bytes, sent);
    assert_eq!(wire.borrow().clocks_set, [IDENTIFY_HZ, PANEL_HZ]);
    assert_panel_has_the_bus(&mut bus, &wire);

    // Pulled and put back, it gets another chance.
    wire.borrow_mut().pull();
    wire.borrow_mut().insert(card.disk.clone());
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_session_that_finds_the_slot_empty_ends_the_refusal() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().card.silent = true;
    assert!(read_file(&mut bus, "BOOK.BIN").is_err());

    wire.borrow_mut().leave();
    assert!(read_file(&mut bus, "BOOK.BIN").is_err());
    wire.borrow_mut().insert(card.disk.clone());
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
}

#[test]
fn pulling_a_silent_card_ends_the_wait() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().card.silent = true;
    wire.borrow_mut().pull_after = Some(100);

    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
    assert!(wire.borrow().card_bytes <= 110);
    assert_panel_has_the_bus(&mut bus, &wire);

    // That says nothing about the card that goes in next.
    wire.borrow_mut().insert(card.disk.clone());
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
}

#[test]
fn a_card_that_answers_without_getting_ready_has_a_limit_too() {
    let never_ready: fn(&mut SdModel) = |card| card.ready_after = usize::MAX / 2;
    let bad_echo: fn(&mut SdModel) = |card| card.bad_echo = true;
    let always_busy: fn(&mut SdModel) = |card| card.busy = usize::MAX;
    for fault in [never_ready, bad_echo, always_busy] {
        let card = card_with("BOOK.BIN", b"text");
        let (mut bus, wire) = bus_with(&card);
        fault(&mut wire.borrow_mut().card);

        assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
        let sent = wire.borrow().card_bytes;
        assert!(sent <= LONGEST_WAIT, "{sent} bytes to a card not ready");
        assert_panel_has_the_bus(&mut bus, &wire);
        assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
        assert_eq!(wire.borrow().card_bytes, sent);
    }
}

#[test]
fn a_slow_card_gets_the_second_it_is_allowed() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().card.misses_cmd0 = 2;
    wire.borrow_mut().card.ready_after = SPEC_READY_BYTES;

    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    assert_eq!(wire.borrow().count(0), 3);
    assert_panel_has_the_bus(&mut bus, &wire);

    // The limit is for identifying. A session may move any amount of data.
    let device = bus.acquire_device().expect("the card is known");
    let mut blocks = vec![Block::new(); 64];
    for _ in 0..4 {
        device.read(&mut blocks, BlockIdx(0)).expect("read a run");
    }
}

#[test]
fn a_card_still_going_in_is_not_refused() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().pull();
    wire.borrow_mut().push_in(card.disk.clone());
    // Its power contacts have not met yet.
    wire.borrow_mut().card.silent = true;
    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));

    wire.borrow_mut().card.silent = false;
    wire.borrow_mut().seat();
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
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

    // Nothing sees the slot empty, so only the mount can tell.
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
fn a_bounce_of_the_switch_does_not_end_a_session() {
    let card = card_with("BOOK.BIN", &[3; 8 * 512]);
    let (mut bus, wire) = bus_with(&card);

    // One as the session starts, then one in the middle of a write.
    wire.borrow_mut().bounce_us = 900;
    FakeCard::new(&mut bus)
        .with_root(|root| {
            let file = root
                .open_file_in_dir("NEW.BIN", Mode::ReadWriteCreate)
                .expect("create a file");
            wire.borrow_mut().bounce_after = Some((700, 900));
            file.write(&[7; 4096]).expect("write it");
            file.close().expect("close it");
        })
        .expect("the session runs");
    assert_eq!(wire.borrow().bounce_after, None, "no bounce happened");
    assert_eq!(wire.borrow().bounce_us, 0, "nothing waited for the switch");
    assert_eq!(wire.borrow().count(0), 1);
    assert_eq!(card.read("NEW.BIN"), Some(vec![7; 4096]));
    assert!(bus.is_warm());
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_write_the_switch_cut_short_is_ended_for_the_card() {
    let card = card_with("BOOK.BIN", b"text");
    let last = card.disk.num_blocks().expect("the image has a size").0 - 4;
    // The write stops in front of a block, or inside one.
    for bytes in [30, 40, 200, 560, 700] {
        let (mut bus, wire) = bus_with(&card);
        wire.borrow_mut().card.cut_short = true;

        let device = bus.acquire_device().expect("the card identifies");
        // The switch reads empty for too long, though the card stays in.
        wire.borrow_mut().bounce_after = Some((bytes, 1_001));
        let written = device.write(&[Block::new(), Block::new(), Block::new()], BlockIdx(last));
        assert!(matches!(written, Err(SdCardError::CardNotFound)));
        bus.release_device();
        // The session takes the card for gone, so it may still hold its data
        // line, which the panel does not use.
        wire.borrow_mut().card_holds_data_line = false;
        assert_panel_has_the_bus(&mut bus, &wire);
        assert!(!matches!(wire.borrow().card.input, Input::Command));

        // The card takes every CMD0 for data until the write is ended.
        assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
        assert_panel_has_the_bus(&mut bus, &wire);
    }
}

#[test]
fn one_bad_answer_does_not_refuse_a_card() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    // Its size arrives with a bad CRC.
    wire.borrow_mut().card.corrupt_next = true;
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    assert_eq!(wire.borrow().count(0), 2);
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_card_that_misses_one_cmd0_reads_the_next() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().card.misses_cmd0 = 1;
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    assert_eq!(wire.borrow().count(0), 2);
}

struct Swapper(Disk);

impl SessionProgress<FakeBus> for Swapper {
    fn now_ms(&mut self) -> u64 {
        0
    }

    fn report(&mut self, device: &mut FakeDevice<'_>, percent: u8) {
        device.lend_panel(|board| {
            board.paint(percent);
            board.wire.borrow_mut().pull();
            board.wire.borrow_mut().insert(self.0.clone());
        });
    }
}

#[test]
fn a_card_swapped_during_a_loan_gets_no_traffic() {
    let first = card_with("BOOK.BIN", b"first");
    let second = card_with("BOOK.BIN", b"second");
    let (mut bus, wire) = bus_with(&first);

    let mut swapper = Swapper(second.disk.clone());
    FakeCard::reporting(&mut bus, &mut swapper)
        .with_root_reporting(|root, sink| {
            sink.report(50);
            let sent = wire.borrow().card_bytes;
            assert!(root.open_file_in_dir("BOOK.BIN", Mode::ReadOnly).is_err());
            assert_eq!(wire.borrow().card_bytes, sent);
        })
        .expect("the session had started");
    assert_panel_has_the_bus(&mut bus, &wire);
    assert!(!bus.is_warm());
    assert_eq!(
        read_file(&mut bus, "BOOK.BIN").as_deref(),
        Ok(&b"second"[..])
    );
}

/// Paints, and notes whether a card was in the slot in SPI mode by then.
#[derive(Default)]
struct ModeAtPaint(Vec<bool>);

impl SessionProgress<FakeBus> for ModeAtPaint {
    fn now_ms(&mut self) -> u64 {
        0
    }

    fn report(&mut self, device: &mut FakeDevice<'_>, percent: u8) {
        device.lend_panel(|board| {
            let in_spi_mode = {
                let wire = board.wire.borrow();
                wire.present && wire.card.spi_mode
            };
            self.0.push(in_spi_mode);
            board.paint(percent);
        });
    }
}

#[test]
fn a_card_swapped_before_a_loan_is_identified_before_the_repaint() {
    let first = card_with("BOOK.BIN", b"first");
    let second = card_with("BOOK.BIN", b"second");
    let third = card_with("BOOK.BIN", b"third");
    let (mut bus, wire) = bus_with(&first);

    let mut painter = ModeAtPaint::default();
    FakeCard::reporting(&mut bus, &mut painter)
        .with_root_reporting(|root, sink| {
            wire.borrow_mut().pull();
            wire.borrow_mut().insert(second.disk.clone());
            sink.report(50);
            // The session was the first card's, so it is over all the same.
            let sent = wire.borrow().card_bytes;
            assert!(root.open_file_in_dir("BOOK.BIN", Mode::ReadOnly).is_err());
            sink.report(60);
            assert_eq!(wire.borrow().card_bytes, sent);
            assert_eq!(wire.borrow().count(0), 1, "the new card is identified once");

            // A third card takes the second one's place in the same session.
            wire.borrow_mut().pull();
            wire.borrow_mut().insert(third.disk.clone());
            sink.report(70);
            assert!(root.open_file_in_dir("BOOK.BIN", Mode::ReadOnly).is_err());
        })
        .expect("the session had started");
    assert_eq!(painter.0, [true, true, true]);
    assert_eq!(wire.borrow().count(0), 1, "and so is the one after it");
    assert_panel_has_the_bus(&mut bus, &wire);
    assert!(bus.is_warm());
    assert_eq!(
        read_file(&mut bus, "BOOK.BIN").as_deref(),
        Ok(&b"third"[..])
    );
    assert_eq!(wire.borrow().count(0), 1);
}

#[test]
fn a_loan_leaves_alone_a_card_it_cannot_identify_yet() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);

    let mut painter = ModeAtPaint::default();
    FakeCard::reporting(&mut bus, &mut painter)
        .with_root_reporting(|_root, sink| {
            // The slot is empty, and then a card is still going in.
            wire.borrow_mut().pull();
            let sent = wire.borrow().card_bytes;
            sink.report(40);
            wire.borrow_mut().push_in(card.disk.clone());
            sink.report(50);
            assert_eq!(wire.borrow().card_bytes, sent);

            // Seated, but it never answers. It costs one wait, not one a loan.
            wire.borrow_mut().card.silent = true;
            wire.borrow_mut().seat();
            sink.report(60);
            let sent = wire.borrow().card_bytes;
            sink.report(70);
            assert_eq!(wire.borrow().card_bytes, sent);
        })
        .expect("the session had started");
    assert_eq!(painter.0, [false; 4]);
    assert_eq!(wire.borrow().panel_bytes, [40, 50, 60, 70]);
    assert_panel_has_the_bus(&mut bus, &wire);
    assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
}

#[test]
fn a_card_swapped_while_a_session_waits_gets_no_traffic() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);

    // An upload session holds the device between uploads.
    let device = bus.acquire_device().expect("the card identifies");
    wire.borrow_mut().pull();
    wire.borrow_mut().insert(card.disk.clone());
    let sent = wire.borrow().card_bytes;
    let mut blocks = [Block::new()];
    assert!(matches!(
        device.read(&mut blocks, BlockIdx(0)),
        Err(SdCardError::CardNotFound)
    ));
    assert_eq!(wire.borrow().card_bytes, sent);
    bus.release_device();
    assert_panel_has_the_bus(&mut bus, &wire);
    assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
}

#[test]
fn a_card_swapped_between_sessions_is_identified_first() {
    let first = card_with("BOOK.BIN", b"first");
    let second = card_with("BOOK.BIN", b"second");
    let (mut bus, wire) = bus_with(&first);
    assert!(read_file(&mut bus, "BOOK.BIN").is_ok());

    wire.borrow_mut().pull();
    wire.borrow_mut().insert(second.disk.clone());
    let device = bus.acquire_device().expect("the new card identifies");
    drop(device);
    assert_eq!(wire.borrow().card.commands, [0, 59, 8, 55, 41, 58, 9]);
}

#[test]
fn a_new_card_is_identified_before_the_next_refresh() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    assert!(read_file(&mut bus, "BOOK.BIN").is_ok());

    // A known card and an empty slot need nothing.
    let sent = wire.borrow().card_bytes;
    bus.identify_new_card();
    wire.borrow_mut().pull();
    bus.identify_new_card();
    assert!(!bus.is_warm());
    // Neither does a card that is still going in.
    wire.borrow_mut().push_in(card.disk.clone());
    bus.identify_new_card();
    assert_eq!(wire.borrow().card_bytes, sent);

    wire.borrow_mut().seat();
    bus.identify_new_card();
    assert!(wire.borrow().card.spi_mode && bus.is_warm());
    assert_panel_has_the_bus(&mut bus, &wire);
    let sent = wire.borrow().card_bytes;
    bus.identify_new_card();
    assert_eq!(wire.borrow().card_bytes, sent);

    // The switch can miss a swap that the polling task sees.
    wire.borrow_mut().pull();
    wire.borrow_mut().insert(card.disk.clone());
    bus.identify_new_card();
    assert!(wire.borrow().card.spi_mode);
}

#[test]
fn an_empty_slot_forgets_the_card_without_the_retry() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    assert!(read_file(&mut bus, "BOOK.BIN").is_ok());
    assert!(bus.is_warm());
    wire.borrow_mut().leave();
    assert!(bus.acquire_device().is_err());
    assert!(!bus.is_warm());
}

#[test]
fn an_invalidated_card_is_identified_again() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    assert!(read_file(&mut bus, "BOOK.BIN").is_ok());
    bus.invalidate_card();
    assert!(!bus.is_warm());
    assert!(read_file(&mut bus, "BOOK.BIN").is_ok());
    assert_eq!(wire.borrow().count(0), 2);
}

#[test]
fn a_session_starts_from_whatever_was_left_selected() {
    let card = card_with("BOOK.BIN", b"text");
    for (panel_selected, card_selected) in [(true, false), (false, true)] {
        let (mut bus, wire) = bus_with(&card);
        wire.borrow_mut().panel_selected = panel_selected;
        wire.borrow_mut().card_selected = card_selected;
        assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
        assert!(wire.borrow().panel_bytes.is_empty());
        assert_panel_has_the_bus(&mut bus, &wire);
    }
}

#[test]
fn a_release_without_a_session_still_deselects_the_card() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    wire.borrow_mut().card_selected = true;
    bus.release_device();
    assert!(wire.borrow().clocks_set.is_empty());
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
    FakeCard::reporting(&mut bus, &mut StuckPainter)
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
fn a_loan_takes_the_bus_from_a_card_left_selected() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    let mut device = bus.acquire_device().expect("the card identifies");
    wire.borrow_mut().card_selected = true;
    device.lend_panel(|board| board.paint(1));
    drop(device);
    bus.release_device();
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
fn a_size_that_cannot_be_read_identifies_the_card_again() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    let device = bus.acquire_device().expect("the card identifies");
    wire.borrow_mut().card.corrupt_reads = true;
    assert!(device.num_blocks().is_err());
    bus.release_device();
    assert!(!bus.is_warm());

    // A card whose size never reads right is refused like a silent one.
    assert!(bus.acquire_device().is_err());
    bus.release_device();
    let sent = wire.borrow().card_bytes;
    assert!(bus.acquire_device().is_err());
    assert_eq!(wire.borrow().card_bytes, sent);
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_pulled_card_is_reported_as_not_found() {
    let card = card_with("BOOK.BIN", b"text");
    let (mut bus, wire) = bus_with(&card);
    let device = bus.acquire_device().expect("the card identifies");
    wire.borrow_mut().leave();
    let mut blocks = [Block::new()];
    assert!(matches!(
        device.read(&mut blocks, BlockIdx(0)),
        Err(SdCardError::CardNotFound)
    ));
    assert!(!wire.borrow().card_selected);
    bus.release_device();
    assert_panel_has_the_bus(&mut bus, &wire);
}

#[test]
fn a_bus_that_fails_is_given_back_and_the_card_not_blamed() {
    let card = card_with("BOOK.BIN", b"text");
    // In the wake clocks, in the first command, and further in.
    for fault in [
        Fault::Unselected,
        Fault::CardAfter(0),
        Fault::CardAfter(9),
        Fault::CardAfter(20),
    ] {
        let (mut bus, wire) = bus_with(&card);
        wire.borrow_mut().fault = Some(fault);
        assert_eq!(read_file(&mut bus, "BOOK.BIN"), Err(SessionError::CardInit));
        assert_eq!(wire.borrow().clocks_set, [IDENTIFY_HZ, PANEL_HZ]);
        assert_panel_has_the_bus(&mut bus, &wire);

        wire.borrow_mut().fault = None;
        assert_eq!(read_file(&mut bus, "BOOK.BIN").as_deref(), Ok(&b"text"[..]));
    }
}

#[test]
fn a_bus_that_fails_during_a_read_is_given_back() {
    let card = card_with("BOOK.BIN", &[5; 1024]);
    let (mut bus, wire) = bus_with(&card);
    FakeCard::new(&mut bus)
        .with_root(|root| {
            let file = root
                .open_file_in_dir("BOOK.BIN", Mode::ReadOnly)
                .expect("open the file");
            wire.borrow_mut().fault = Some(Fault::CardAfter(8));
            let mut blocks = vec![Block::new(); 2];
            assert!(file.read_blocks(&mut blocks).is_err());
            assert!(!wire.borrow().card_selected);
        })
        .expect("the session had started");
    assert_panel_has_the_bus(&mut bus, &wire);
    assert!(!bus.is_warm());

    wire.borrow_mut().fault = None;
    assert_eq!(
        read_file(&mut bus, "BOOK.BIN").as_deref(),
        Ok(&[5; 1024][..])
    );
}
