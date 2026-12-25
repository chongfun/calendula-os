//! A card on the panel's SPI bus.
//!
//! [`SharedBus`] keeps the two apart. Between sessions the bus belongs to the
//! panel and runs at its clock. A card session borrows the whole bus, so the
//! panel can only be reached through [`SpiCard::lend_panel`]. A board supplies
//! its pins and its SPI peripheral through [`SharedSpi`].

use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{ErrorKind, ErrorType, Operation, SpiBus, SpiDevice};
use embedded_sdmmc::embedded_sdmmc_types::sdcard::CardType;
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx, SdCard, SdCardError};

use crate::card::{SessionError, StorageTransport};

/// The fastest clock the SD specification allows while a card identifies.
pub const IDENTIFY_HZ: u32 = 400_000;

/// At least 74 clocks have to pass before the first command.
const WAKE_BYTES: usize = 10;
/// A card lets go of its data line within 8 clocks of being deselected.
const IDLE_BYTES: usize = 2;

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
    /// Whether the slot holds a card right now.
    fn card_present(&self) -> bool;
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
    /// Set when the slot is seen empty during a session. The rest of that
    /// session is refused even if a card comes back, because that card has not
    /// been identified.
    removed: bool,
    /// Whether a session has moved the bus off the panel's clock.
    taken: bool,
    /// Whether the empty slot has been logged since the last card.
    logged_empty: bool,
}

impl<B: SharedSpi> SharedBus<B> {
    /// Take over a bus that runs at the panel's clock with nothing selected.
    pub fn new(board: B) -> Self {
        Self {
            board,
            identified: None,
            removed: false,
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

    /// Whether the card may be sent anything in this session.
    fn card_answers(&mut self) -> bool {
        if !self.removed && !self.board.card_present() {
            self.removed = true;
            self.identified = None;
            slog!("sd: card removed during a session");
        }
        !self.removed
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
        if !self.board.card_present() {
            self.identified = None;
            if !self.logged_empty {
                self.logged_empty = true;
                slog!("sd: no card in the slot");
            }
            return Err(SessionError::CardInit);
        }
        self.logged_empty = false;
        self.removed = false;
        self.taken = true;
        self.board.deselect_panel();
        self.board.deselect_card();
        // A card that is already identified ignores these clocks.
        self.board.set_clock(IDENTIFY_HZ);
        self.clock_idle::<WAKE_BYTES>()
            .map_err(|_| SessionError::CardInit)?;

        let identified = self.identified;
        let delay = self.board.delay();
        let card = SdCard::new(CardSpi { bus: self }, delay);
        if let Some(card_type) = identified {
            B::mark_identified(&card, card_type);
        } else {
            // Reading the capacity identifies the card first.
            let blocks = card.num_blocks().map_err(|error| {
                slog!("sd: card init failed: {:?}", error);
                SessionError::CardInit
            })?;
            let card_type = card.get_card_type();
            slog!(
                "sd: card init ok type={:?} blocks={} hz={}",
                card_type,
                blocks.0,
                B::CARD_HZ
            );
            card.spi(|spi| spi.bus.identified = card_type);
        }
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
    /// and the clock is the panel's until `f` returns.
    pub fn lend_panel<R>(&mut self, f: impl FnOnce(&mut B) -> R) -> R {
        self.card.spi(|spi| {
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
                spi.bus.identified = None;
                if spi.bus.removed {
                    SdCardError::CardNotFound
                } else {
                    error
                }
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
    Spi(ErrorKind),
}

impl embedded_hal::spi::Error for CardSpiError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Removed => ErrorKind::Other,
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

impl<B: SharedSpi> SpiDevice for CardSpi<'_, B> {
    /// The slot is checked before every transaction. The driver polls a silent
    /// card for seconds, and a poll is a transaction, so a card that is pulled
    /// ends the wait at once.
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), CardSpiError> {
        if !self.bus.card_answers() {
            return Err(CardSpiError::Removed);
        }
        let board = &mut self.bus.board;
        board.select_card();
        let result = operations
            .iter_mut()
            .try_for_each(|operation| run_operation::<B>(board, operation));
        // The bus has to be idle before the card is deselected, error or not.
        let flushed = board.spi_mut().flush();
        board.deselect_card();
        result
            .and(flushed)
            .map_err(|error| CardSpiError::Spi(embedded_hal::spi::Error::kind(&error)))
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
