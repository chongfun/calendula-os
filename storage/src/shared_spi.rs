//! A card on the panel's SPI bus.
//!
//! [`SharedBus`] keeps the two apart. Between sessions the bus belongs to the
//! panel and runs at its clock. A card session borrows the whole bus, so the
//! panel can only be reached through [`SpiCard::lend_panel`]. A board supplies
//! its pins and its SPI peripheral through [`SharedSpi`].

use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{ErrorKind, ErrorType, Operation, SpiBus, SpiDevice};
use embedded_sdmmc::embedded_sdmmc_types::sdcard::CardType;
use embedded_sdmmc::sdcard::spi::AcquireOpts;
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx, SdCard, SdCardError};

use crate::card::{SessionError, StorageTransport};

/// The fastest clock the SD specification allows while a card identifies.
pub const IDENTIFY_HZ: u32 = 400_000;

/// At least 74 clocks have to pass before the first command.
const WAKE_BYTES: usize = 10;
/// A card lets go of its data line within 8 clocks of being deselected.
const IDLE_BYTES: usize = 2;
/// The most bytes one identification may clock, which take 1.5 s at
/// [`IDENTIFY_HZ`]. The specification gives a card one second to get ready after
/// CMD0, and a card that misses the first two CMD0 has used 0.4 s before that.
const IDENTIFY_BYTES: usize = 75_000;
/// Ends a multi-block write.
const STOP_WRITING: u8 = 0xFD;
const COMMAND_BYTES: usize = 6;

/// The slot is empty once this many samples in a row say so. The switch has no
/// filter, so a bounce with the card seated can read as an empty slot.
const EMPTY_SAMPLES: u32 = 5;
const EMPTY_SAMPLE_GAP_US: u32 = 250;

/// What a task that polls the slot's switch has seen. A session looks at the
/// switch only while it talks to the card, so the watch catches a card swapped
/// in between. One task calls [`note`](Self::note), and the bus reads the result.
pub struct SlotWatch {
    empty_polls: AtomicU8,
    seated_polls: AtomicU8,
    times_emptied: AtomicU32,
}

impl SlotWatch {
    /// Polls in a row that make the slot empty.
    const EMPTY_POLLS: u8 = 2;
    /// Polls in a row after which a new card is all the way in. At the input
    /// task's 15 ms they take 300 ms.
    const SEATED_POLLS: u8 = 20;

    /// A card that is in the slot at boot counts as seated.
    pub const fn new() -> Self {
        Self {
            empty_polls: AtomicU8::new(0),
            seated_polls: AtomicU8::new(Self::SEATED_POLLS),
            times_emptied: AtomicU32::new(0),
        }
    }

    pub fn note(&self, present: bool) {
        // Only the polling task writes these, so a load and a store are enough.
        if present {
            self.empty_polls.store(0, Ordering::Relaxed);
            let seated = self.seated_polls.load(Ordering::Relaxed);
            self.seated_polls
                .store((seated + 1).min(Self::SEATED_POLLS), Ordering::Relaxed);
            return;
        }
        // A card that is still going in starts its count again. A seated one
        // stays seated until the slot is empty, so a bounce does not unseat it.
        if self.seated_polls.load(Ordering::Relaxed) < Self::SEATED_POLLS {
            self.seated_polls.store(0, Ordering::Relaxed);
        }
        let empty = self.empty_polls.load(Ordering::Relaxed);
        if empty == Self::EMPTY_POLLS {
            return;
        }
        self.empty_polls.store(empty + 1, Ordering::Relaxed);
        if empty + 1 == Self::EMPTY_POLLS {
            self.seated_polls.store(0, Ordering::Relaxed);
            let times = self.times_emptied.load(Ordering::Relaxed);
            self.times_emptied
                .store(times.wrapping_add(1), Ordering::Release);
        }
    }

    fn times_emptied(&self) -> u32 {
        self.times_emptied.load(Ordering::Acquire)
    }

    fn card_is_seated(&self) -> bool {
        self.seated_polls.load(Ordering::Relaxed) == Self::SEATED_POLLS
    }
}

impl Default for SlotWatch {
    fn default() -> Self {
        Self::new()
    }
}

/// What a board supplies: the SPI peripheral, both chip selects, and the slot's
/// card-detect switch.
pub trait SharedSpi: Sized {
    type Spi: SpiBus<u8>;
    type Delay: DelayNs;

    /// The clock the panel needs, which the bus runs at between sessions.
    const PANEL_HZ: u32;
    /// The clock for card data, once the card is identified.
    const CARD_HZ: u32;

    fn spi_mut(&mut self) -> &mut Self::Spi;
    fn set_clock(&mut self, hz: u32);
    fn deselect_panel(&mut self);
    fn select_card(&mut self);
    fn deselect_card(&mut self);
    /// What the slot's switch reads right now, bounces included.
    fn card_present(&self) -> bool;
    /// What the task that polls the same switch has seen.
    fn slot_watch(&self) -> &SlotWatch;
    fn delay(&self) -> Self::Delay;

    /// Call the unsafe [`SdCard::mark_card_as_init`], since this crate allows no
    /// unsafe code. A session has identified the card as `card_type`, and since
    /// then no operation has failed and the slot was not seen empty.
    fn mark_identified(card: &SdCard<CardSpi<'_, Self>, Self::Delay>, card_type: CardType);
}

/// The bus, and what is known about the card on it.
pub struct SharedBus<B> {
    board: B,
    /// The card an earlier session identified, which needs no identification
    /// while it stays powered and in the slot.
    identified: Option<CardType>,
    /// Set when the card in the slot could not be identified. It gets no more
    /// traffic until the slot has been empty, so a bad card costs one wait and
    /// not one for each session.
    refused: bool,
    /// Set when the slot is found to have been empty during a session. The rest
    /// of that session is refused even if a card comes back, because that card
    /// has not been identified.
    removed: bool,
    /// The [`SlotWatch`] count this bus has acted on.
    times_emptied: u32,
    /// The bytes left for the identification under way.
    identify_bytes: Option<usize>,
    /// Whether the SPI peripheral failed during the identification under way.
    bus_failed: bool,
    /// Whether a session has moved the bus off the panel's clock.
    taken: bool,
    /// Whether the empty slot has been logged since the last card.
    logged_empty: bool,
}

impl<B: SharedSpi> SharedBus<B> {
    /// Take over a bus that runs at the panel's clock with nothing selected.
    pub fn new(board: B) -> Self {
        Self {
            times_emptied: board.slot_watch().times_emptied(),
            board,
            identified: None,
            refused: false,
            removed: false,
            identify_bytes: None,
            bus_failed: false,
            taken: false,
            logged_empty: false,
        }
    }

    pub fn board(&self) -> &B {
        &self.board
    }

    pub fn board_mut(&mut self) -> &mut B {
        &mut self.board
    }

    /// Identify a card that no session has met yet. The panel shares the bus, and
    /// a card leaves it alone only once it is in SPI mode, so call this before a
    /// refresh. A card that is known or refused gets no traffic.
    pub fn identify_new_card(&mut self) {
        if self.was_emptied() {
            self.forget_card();
        }
        if self.new_card_is_seated() {
            // A failure is logged and remembered, and the refresh goes on.
            let _ = self.acquire_device();
            self.release_device();
        }
    }

    /// Whether a card that no session has met is all the way in.
    fn new_card_is_seated(&self) -> bool {
        let is_new = self.identified.is_none() && !self.refused;
        is_new && self.board.card_present() && self.board.slot_watch().card_is_seated()
    }

    /// Identify a card that took the place of this session's card, before the
    /// panel gets the bus. The session stays over, because its files were the
    /// other card's.
    fn identify_swapped_card(&mut self) {
        if self.card_answers() || !self.new_card_is_seated() {
            return;
        }
        self.removed = false;
        self.board.deselect_card();
        self.board.set_clock(IDENTIFY_HZ);
        if self.clock_idle::<WAKE_BYTES>().is_ok() {
            // A failure is logged and remembered, and the repaint goes on.
            self.identified = self.identify().ok();
            // As after a session, the card lets go of its data line.
            let _ = self.clock_idle::<IDLE_BYTES>();
        }
        self.removed = true;
    }

    /// Whether the slot has been empty since the last call.
    fn was_emptied(&mut self) -> bool {
        let times = self.board.slot_watch().times_emptied();
        core::mem::replace(&mut self.times_emptied, times) != times
    }

    /// Whether the slot is empty now. Only a switch that reads empty is waited
    /// for, so this takes no time while a card is in.
    fn slot_is_empty(&self) -> bool {
        (0..EMPTY_SAMPLES).all(|sample| {
            if sample > 0 {
                self.board.delay().delay_us(EMPTY_SAMPLE_GAP_US);
            }
            !self.board.card_present()
        })
    }

    /// The next card has to be identified, and may be a different one.
    fn forget_card(&mut self) {
        self.identified = None;
        self.refused = false;
    }

    /// Whether the card may be sent anything in this session.
    fn card_answers(&mut self) -> bool {
        // The watch is read even after the session's card left, because a card
        // that a loan identified since can leave as well.
        if self.was_emptied() || (!self.removed && self.slot_is_empty()) {
            self.forget_card();
            if !core::mem::replace(&mut self.removed, true) {
                slog!("sd: card removed during a session");
            }
        }
        !self.removed
    }

    /// Take `bytes` off what the identification under way may still clock.
    fn may_clock(&mut self, bytes: usize) -> bool {
        let Some(left) = &mut self.identify_bytes else {
            return true;
        };
        let rest = left.checked_sub(bytes);
        *left = rest.unwrap_or(0);
        rest.is_some()
    }

    fn driver(&mut self, cmd0_retries: u32) -> SdCard<CardSpi<'_, B>, B::Delay> {
        let delay = self.board.delay();
        let options = AcquireOpts {
            use_crc: true,
            acquire_retries: cmd0_retries,
        };
        SdCard::new_with_options(CardSpi { bus: self }, delay, options)
    }

    /// Identify the card in the slot, or refuse it from now on.
    fn identify(&mut self) -> Result<CardType, SessionError> {
        // A card that is still going in may answer once it is seated.
        let seated = self.board.slot_watch().card_is_seated();
        self.identify_bytes = Some(IDENTIFY_BYTES);
        self.bus_failed = false;
        let mut result = self.send_identification(0);
        if result.is_err() {
            // One bad answer should not refuse a good card. An error here comes
            // back from the next attempt as well.
            let _ = CardSpi { bus: self }.end_abandoned_write();
            result = self.send_identification(1);
        }
        self.identify_bytes = None;
        result.map_err(|error| {
            self.refused = seated && !self.removed && !self.bus_failed;
            slog!(
                "sd: card init failed: {:?} refused_until_pulled={}",
                error,
                self.refused
            );
            SessionError::CardInit
        })
    }

    /// The driver polls about 10,000 bytes for an answer to each CMD0, which is
    /// 0.2 s on the wire and 0.1 s of delays, so `cmd0_retries` has to be small.
    fn send_identification(&mut self, cmd0_retries: u32) -> Result<CardType, SdCardError> {
        let card = self.driver(cmd0_retries);
        // Reading the capacity identifies the card first.
        let blocks = card.num_blocks()?;
        let card_type = card.get_card_type().ok_or(SdCardError::CardNotFound)?;
        slog!(
            "sd: card init ok type={:?} blocks={} hz={}",
            card_type,
            blocks.0,
            B::CARD_HZ
        );
        Ok(card_type)
    }

    /// Clock bytes past the card. Nothing is selected while they go out.
    fn clock_idle<const N: usize>(&mut self) -> Result<(), <B::Spi as ErrorType>::Error> {
        let spi = self.board.spi_mut();
        let sent = spi.transfer_in_place(&mut [0xFF; N]);
        // The clock changes next, so the bus has to be idle even after an error.
        sent.and(spi.flush())
    }
}

impl<B: SharedSpi> StorageTransport for SharedBus<B> {
    type Device<'a>
        = SpiCard<'a, B>
    where
        Self: 'a;

    fn is_warm(&self) -> bool {
        self.identified.is_some()
    }

    fn invalidate_card(&mut self) {
        self.identified = None;
    }

    fn acquire_device(&mut self) -> Result<SpiCard<'_, B>, SessionError> {
        if self.was_emptied() {
            self.forget_card();
        }
        if self.slot_is_empty() {
            self.forget_card();
            if !self.logged_empty {
                self.logged_empty = true;
                slog!("sd: no card in the slot");
            }
            return Err(SessionError::CardInit);
        }
        self.logged_empty = false;
        if self.refused {
            return Err(SessionError::CardInit);
        }
        self.removed = false;
        self.taken = true;
        self.board.deselect_panel();
        self.board.deselect_card();
        // A card that is already identified ignores these clocks.
        self.board.set_clock(IDENTIFY_HZ);
        self.clock_idle::<WAKE_BYTES>()
            .map_err(|_| SessionError::CardInit)?;

        let card_type = match self.identified {
            Some(card_type) => card_type,
            None => self.identify()?,
        };
        self.identified = Some(card_type);
        // This driver is told the type, so it does not send CMD0.
        let card = self.driver(0);
        B::mark_identified(&card, card_type);
        card.spi(|spi| spi.bus.board.set_clock(B::CARD_HZ));
        Ok(SpiCard { card })
    }

    fn release_device(&mut self) {
        self.board.deselect_card();
        if !core::mem::take(&mut self.taken) {
            return;
        }
        if self.card_answers() {
            let _ = self.clock_idle::<IDLE_BYTES>();
        }
        self.board.set_clock(B::PANEL_HZ);
    }
}

/// The card during one session, which holds the bus and the panel with it.
pub struct SpiCard<'a, B: SharedSpi> {
    card: SdCard<CardSpi<'a, B>, B::Delay>,
}

impl<B: SharedSpi> SpiCard<'_, B> {
    /// Hand the panel the bus between card operations. The card is deselected
    /// and the clock is the panel's until `f` returns. A card swapped in during
    /// the session is identified first, as one is before any other refresh.
    pub fn lend_panel<R>(&mut self, f: impl FnOnce(&mut B) -> R) -> R {
        self.card.spi(|spi| {
            spi.bus.identify_swapped_card();
            let board = &mut spi.bus.board;
            board.deselect_card();
            board.set_clock(B::PANEL_HZ);
            let result = f(board);
            board.deselect_panel();
            board.set_clock(B::CARD_HZ);
            result
        })
    }

    pub fn card_type(&self) -> Option<CardType> {
        self.card.get_card_type()
    }

    /// Identify the card again in the next session if this operation failed.
    fn checked<T>(&self, result: Result<T, SdCardError>) -> Result<T, SdCardError> {
        result.map_err(|error| {
            self.card.spi(|spi| {
                // The bus forgot this session's card when it left. The failure
                // sent nothing, so a card that a later loan identified stays known.
                if spi.bus.removed {
                    return SdCardError::CardNotFound;
                }
                spi.bus.identified = None;
                error
            })
        })
    }
}

impl<B: SharedSpi> BlockDevice for SpiCard<'_, B> {
    type Error = SdCardError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), SdCardError> {
        self.checked(self.card.read(blocks, start))
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), SdCardError> {
        self.checked(self.card.write(blocks, start))
    }

    fn num_blocks(&self) -> Result<BlockCount, SdCardError> {
        self.checked(self.card.num_blocks())
    }
}

/// Why nothing, or not everything, reached the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardSpiError {
    /// The slot is empty, or was during this session.
    Removed,
    /// The identification used up [`IDENTIFY_BYTES`].
    TimedOut,
    Spi(ErrorKind),
}

impl embedded_hal::spi::Error for CardSpiError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Removed | Self::TimedOut => ErrorKind::Other,
            Self::Spi(kind) => *kind,
        }
    }
}

/// The card's end of the bus, as the SD driver sees it.
pub struct CardSpi<'a, B> {
    bus: &'a mut SharedBus<B>,
}

impl<B> ErrorType for CardSpi<'_, B> {
    type Error = CardSpiError;
}

impl<B: SharedSpi> CardSpi<'_, B> {
    /// End a multi-block write that an earlier session left unfinished. The
    /// unanswered CMD0 filled the block under way, and the CRC refuses that block.
    /// A card in SPI mode ignores the token otherwise. A card in SD mode reads the
    /// token as a command start, and the clocks after it complete that command.
    fn end_abandoned_write(&mut self) -> Result<(), CardSpiError> {
        let mut token = [0xFF; 1 + COMMAND_BYTES];
        token[0] = STOP_WRITING;
        self.write(&token)?;
        // The card holds its data line low until its last block is written.
        let mut line = [0x00];
        while line != [0xFF] {
            line = [0xFF];
            self.transfer_in_place(&mut line)?;
        }
        Ok(())
    }
}

impl<B: SharedSpi> SpiDevice for CardSpi<'_, B> {
    /// The slot is checked before every transaction. The driver polls a silent
    /// card thousands of times, and a poll is a transaction, so a card that is
    /// pulled ends the wait at once.
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), CardSpiError> {
        if !self.bus.card_answers() {
            return Err(CardSpiError::Removed);
        }
        if !self
            .bus
            .may_clock(operations.iter().map(clocked_bytes).sum())
        {
            return Err(CardSpiError::TimedOut);
        }
        let board = &mut self.bus.board;
        board.select_card();
        let result = operations
            .iter_mut()
            .try_for_each(|operation| run_operation::<B>(board, operation));
        // The bus has to be idle before the card is deselected, error or not.
        let flushed = board.spi_mut().flush();
        board.deselect_card();
        result.and(flushed).map_err(|error| {
            self.bus.bus_failed = true;
            CardSpiError::Spi(embedded_hal::spi::Error::kind(&error))
        })
    }
}

fn clocked_bytes(operation: &Operation<'_, u8>) -> usize {
    match operation {
        Operation::Read(buffer) => buffer.len(),
        Operation::Write(buffer) => buffer.len(),
        Operation::Transfer(read, write) => read.len().max(write.len()),
        Operation::TransferInPlace(buffer) => buffer.len(),
        Operation::DelayNs(_) => 0,
    }
}

/// A card has to see its data line high while it is only being read, so reads
/// send 0xFF.
fn run_operation<B: SharedSpi>(
    board: &mut B,
    operation: &mut Operation<'_, u8>,
) -> Result<(), <B::Spi as ErrorType>::Error> {
    match operation {
        Operation::Read(buffer) => {
            buffer.fill(0xFF);
            board.spi_mut().transfer_in_place(buffer)
        }
        Operation::Write(buffer) => board.spi_mut().write(buffer),
        Operation::Transfer(read, write) => {
            let common = read.len().min(write.len());
            let (sent, rest) = write.split_at(common);
            read[..common].copy_from_slice(sent);
            read[common..].fill(0xFF);
            board.spi_mut().transfer_in_place(read)?;
            if rest.is_empty() {
                return Ok(());
            }
            board.spi_mut().write(rest)
        }
        Operation::TransferInPlace(buffer) => board.spi_mut().transfer_in_place(buffer),
        Operation::DelayNs(ns) => {
            board.delay().delay_ns(*ns);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::convert::Infallible;
    use std::vec::Vec;

    use super::*;

    #[test]
    fn a_slot_is_empty_after_two_polls_in_a_row() {
        let watch = SlotWatch::new();
        for present in [true, false, true, false, true] {
            watch.note(present);
        }
        assert_eq!(watch.times_emptied(), 0);
        assert!(watch.card_is_seated());

        for _ in 0..600 {
            watch.note(false);
        }
        assert_eq!(watch.times_emptied(), 1, "one card left, once");
        assert!(!watch.card_is_seated());
        watch.note(true);
        watch.note(false);
        watch.note(false);
        assert_eq!(watch.times_emptied(), 2);
    }

    #[test]
    fn a_card_is_seated_once_the_switch_has_settled() {
        let watch = SlotWatch::new();
        watch.note(false);
        watch.note(false);
        for _ in 1..SlotWatch::SEATED_POLLS {
            watch.note(true);
        }
        assert!(!watch.card_is_seated());
        for _ in 0..600 {
            watch.note(true);
            assert!(watch.card_is_seated());
        }
    }

    #[test]
    fn a_gap_while_a_card_goes_in_starts_the_count_again() {
        let watch = SlotWatch::new();
        watch.note(false);
        watch.note(false);
        for _ in 1..SlotWatch::SEATED_POLLS {
            watch.note(true);
        }
        // One empty poll is not a removal, but the switch has not settled.
        watch.note(false);
        watch.note(true);
        assert_eq!(watch.times_emptied(), 1);
        assert!(!watch.card_is_seated());
        for _ in 2..SlotWatch::SEATED_POLLS {
            watch.note(true);
        }
        assert!(!watch.card_is_seated());
        watch.note(true);
        assert!(watch.card_is_seated());

        // Seated, it stays so through a bounce.
        watch.note(false);
        assert!(watch.card_is_seated());
    }

    /// Answers each byte with its bitwise complement.
    #[derive(Default)]
    struct Recorder {
        sent: Vec<u8>,
        delayed_ns: std::rc::Rc<core::cell::Cell<u32>>,
    }

    impl ErrorType for Recorder {
        type Error = Infallible;
    }

    impl SpiBus for Recorder {
        fn read(&mut self, _words: &mut [u8]) -> Result<(), Infallible> {
            panic!("a plain read leaves what goes out to the peripheral");
        }

        fn write(&mut self, words: &[u8]) -> Result<(), Infallible> {
            self.sent.extend(words);
            Ok(())
        }

        fn transfer(&mut self, _read: &mut [u8], _write: &[u8]) -> Result<(), Infallible> {
            panic!("transfers go out in place");
        }

        fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Infallible> {
            for word in words {
                self.sent.push(*word);
                *word = !*word;
            }
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
    }

    struct RecordedDelay(std::rc::Rc<core::cell::Cell<u32>>);

    impl DelayNs for RecordedDelay {
        fn delay_ns(&mut self, ns: u32) {
            self.0.set(self.0.get() + ns);
        }
    }

    impl SharedSpi for Recorder {
        type Spi = Self;
        type Delay = RecordedDelay;
        const PANEL_HZ: u32 = 1;
        const CARD_HZ: u32 = 2;

        fn spi_mut(&mut self) -> &mut Self {
            self
        }

        fn set_clock(&mut self, _hz: u32) {}
        fn deselect_panel(&mut self) {}
        fn select_card(&mut self) {}
        fn deselect_card(&mut self) {}

        fn card_present(&self) -> bool {
            true
        }

        fn slot_watch(&self) -> &SlotWatch {
            static WATCH: SlotWatch = SlotWatch::new();
            &WATCH
        }

        fn delay(&self) -> RecordedDelay {
            RecordedDelay(self.delayed_ns.clone())
        }

        fn mark_identified(_: &SdCard<CardSpi<'_, Self>, RecordedDelay>, _: CardType) {
            unreachable!("no driver runs here");
        }
    }

    /// The driver uses only some of these. The rest have to be right for the
    /// day it changes.
    #[test]
    fn every_operation_sends_idle_bytes_where_it_only_reads() {
        let mut bus = SharedBus::new(Recorder::default());
        let (mut read, mut short, mut long) = ([0; 2], [0; 1], [0; 3]);
        let mut in_place = [0x21];
        let mut operations = [
            Operation::Read(&mut read),
            Operation::DelayNs(70),
            Operation::Transfer(&mut short, &[0x01, 0x02, 0x03]),
            Operation::Transfer(&mut long, &[0x11]),
            Operation::Write(&[0x31]),
            Operation::TransferInPlace(&mut in_place),
        ];
        let clocked: usize = operations.iter().map(clocked_bytes).sum();
        CardSpi { bus: &mut bus }
            .transaction(&mut operations)
            .expect("nothing fails");

        let board = bus.board();
        assert_eq!(
            board.sent,
            [0xFF, 0xFF, 0x01, 0x02, 0x03, 0x11, 0xFF, 0xFF, 0x31, 0x21]
        );
        assert_eq!(clocked, board.sent.len());
        assert_eq!(board.delayed_ns.get(), 70);
        assert_eq!((read, short), ([0x00; 2], [0xFE]));
        assert_eq!((long, in_place), ([0xEE, 0x00, 0x00], [0xDE]));
    }
}
