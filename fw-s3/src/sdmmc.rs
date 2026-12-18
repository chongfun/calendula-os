//! Native 1-bit SDMMC storage transport on ESP32-S3 (`SDHOST` slot 0).
//!
//! Pins: `CLK=GPIO41`, `CMD=GPIO42`, `D0=GPIO40`, active-low power enable `GPIO5`.

use core::cell::RefCell;

use embassy_time::{block_for, Duration, Instant};
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};
use esp_hal::dma::aligned::{DmaAlignedMut, InternalMemory};
use esp_hal::gpio::Output;
use esp_hal::sdmmc::{BlockingError, BusWidth, CommandFlags, ResponseLen, Slot};
use esp_hal::Blocking;
use static_cell::ConstStaticCell;
use storage::card::{SessionError, StorageTransport};

/// 1-bit SDMMC data frequency (Default Speed SDR, up to 25 MHz per SD spec).
const SD_IDENT_HZ: u32 = 400_000;
const SD_DATA_HZ: u32 = 20_000_000;

/// Multi-block DMA bounce buffer size (8 * 512 = 4 KiB in internal DRAM).
const SD_BOUNCE_BLOCKS: usize = 8;
const SD_BOUNCE_BYTES: usize = SD_BOUNCE_BLOCKS * Block::LEN;

static SD_BOUNCE: ConstStaticCell<InternalMemory<[u8; SD_BOUNCE_BYTES]>> =
    ConstStaticCell::new(InternalMemory::new([0u8; SD_BOUNCE_BYTES]));

#[derive(Clone, Copy, Debug)]
struct CardInfo {
    rca: u16,
    is_sdhc: bool,
    num_blocks: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdmmcError {
    NotInitialized,
    Command(BlockingError),
    DmaBuf,
    OutOfRange,
    WriteTimeout,
    CardStatus(u32),
}

impl core::fmt::Display for SdmmcError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotInitialized => f.write_str("sdmmc not initialized"),
            Self::Command(err) => write!(f, "sdmmc command error: {:?}", err),
            Self::DmaBuf => f.write_str("sdmmc dma buffer error"),
            Self::OutOfRange => f.write_str("sdmmc block out of range"),
            Self::WriteTimeout => f.write_str("sdmmc write busy timeout"),
            Self::CardStatus(r1) => write!(f, "sdmmc card status error: 0x{:08x}", r1),
        }
    }
}

impl core::error::Error for SdmmcError {}

pub struct SdmmcBus {
    slot: Slot<'static, 0, Blocking>,
    power: Output<'static>,
    bounce: &'static mut InternalMemory<[u8; SD_BOUNCE_BYTES]>,
    card: Option<CardInfo>,
}

impl SdmmcBus {
    pub fn new(slot: Slot<'static, 0, Blocking>, power: Output<'static>) -> Self {
        Self {
            slot,
            power,
            bounce: SD_BOUNCE.take(),
            card: None,
        }
    }

    pub fn power_pin_mut(&mut self) -> &mut Output<'static> {
        self.card = None;
        &mut self.power
    }

    fn forget_card(&mut self) {
        self.card = None;
    }

    fn power_cycle(&mut self) {
        self.card = None;
        self.power.set_high();
        block_for(Duration::from_millis(10));
        self.power.set_low();
        block_for(Duration::from_millis(25));
    }

    fn wait_flags() -> CommandFlags {
        CommandFlags {
            wait_complete: true,
            stop_abort: false,
            busy: false,
        }
    }

    fn init_card(&mut self) -> Result<CardInfo, SessionError> {
        self.power_cycle();
        if self
            .slot
            .set_bus_low_level(BusWidth::Bit1, SD_IDENT_HZ)
            .is_err()
        {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }
        if self.slot.send_init_sequence().is_err() {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }

        // CMD0: GO_IDLE_STATE
        if self
            .slot
            .command_blocking(0, 0, ResponseLen::None, false, CommandFlags::default())
            .is_err()
        {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }
        block_for(Duration::from_millis(2));

        // CMD8: SEND_IF_COND (0x1AA = 2.7-3.6V + check pattern 0xAA)
        let sd_v2 = match self.slot.command_blocking(
            8,
            0x0000_01AA,
            ResponseLen::Short,
            true,
            Self::wait_flags(),
        ) {
            Ok(resp) => (resp[0] & 0x0FFF) == 0x01AA,
            Err(_) => false,
        };

        // ACMD41: SD_SEND_OP_COND. If CMD55 fails cleanly several times in a
        // row, no card is answering in the slot; fail fast instead of blocking
        // the executor for the full power-up window.
        let acmd41_arg = if sd_v2 { 0x4030_0000 } else { 0x0030_0000 };
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut cmd55_misses = 0u8;
        let is_sdhc = loop {
            if self
                .slot
                .command_blocking(55, 0, ResponseLen::Short, true, Self::wait_flags())
                .is_err()
            {
                cmd55_misses = cmd55_misses.saturating_add(1);
                if cmd55_misses >= 5 || Instant::now() >= deadline {
                    self.power.set_high();
                    return Err(SessionError::CardInit);
                }
                block_for(Duration::from_millis(10));
                continue;
            }
            cmd55_misses = 0;
            if let Ok(resp) = self.slot.command_blocking(
                41,
                acmd41_arg,
                ResponseLen::Short,
                false,
                Self::wait_flags(),
            ) {
                let ocr = resp[0];
                if (ocr & (1 << 31)) != 0 {
                    break sd_v2 && (ocr & (1 << 30)) != 0;
                }
            }
            if Instant::now() >= deadline {
                self.power.set_high();
                return Err(SessionError::CardInit);
            }
            block_for(Duration::from_millis(10));
        };

        // CMD2: ALL_SEND_CID
        if self
            .slot
            .command_blocking(2, 0, ResponseLen::Long, false, Self::wait_flags())
            .is_err()
        {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }

        // CMD3: SEND_RELATIVE_ADDR
        let mut rca = 0u16;
        for _ in 0..4 {
            let Ok(resp) =
                self.slot
                    .command_blocking(3, 0, ResponseLen::Short, true, Self::wait_flags())
            else {
                self.power.set_high();
                return Err(SessionError::CardInit);
            };
            rca = (resp[0] >> 16) as u16;
            if rca != 0 {
                break;
            }
        }
        if rca == 0 {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }

        // CMD9: SEND_CSD (addressed via RCA << 16 in standby state)
        let Ok(csd) = self.slot.command_blocking(
            9,
            u32::from(rca) << 16,
            ResponseLen::Long,
            false,
            Self::wait_flags(),
        ) else {
            self.power.set_high();
            return Err(SessionError::CardInit);
        };
        let Some(num_blocks) = parse_csd_blocks(csd) else {
            self.power.set_high();
            return Err(SessionError::CardInit);
        };

        // CMD7: SELECT_CARD -> transfer state
        if self
            .slot
            .command_blocking(
                7,
                u32::from(rca) << 16,
                ResponseLen::Short,
                true,
                CommandFlags {
                    wait_complete: true,
                    stop_abort: false,
                    busy: true,
                },
            )
            .is_err()
        {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }

        // Force 1-bit bus width (ACMD6 arg 0) matching GPIO40 D0-only wiring.
        let _ = self.slot.command_blocking(
            55,
            u32::from(rca) << 16,
            ResponseLen::Short,
            true,
            Self::wait_flags(),
        );
        let _ = self
            .slot
            .command_blocking(6, 0, ResponseLen::Short, true, Self::wait_flags());

        if !is_sdhc
            && self
                .slot
                .command_blocking(
                    16,
                    Block::LEN_U32,
                    ResponseLen::Short,
                    true,
                    Self::wait_flags(),
                )
                .is_err()
        {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }

        if self
            .slot
            .set_bus_low_level(BusWidth::Bit1, SD_DATA_HZ)
            .is_err()
        {
            self.power.set_high();
            return Err(SessionError::CardInit);
        }

        let info = CardInfo {
            rca,
            is_sdhc,
            num_blocks,
        };
        self.card = Some(info);
        esp_println::println!(
            "s3-sdmmc: card init ok sdhc={} blocks={} hz={}",
            is_sdhc,
            num_blocks,
            SD_DATA_HZ,
        );
        Ok(info)
    }

    fn ensure_card(&mut self) -> Result<CardInfo, SessionError> {
        if let Some(info) = self.card {
            let _ = self.slot.set_bus_low_level(BusWidth::Bit1, SD_DATA_HZ);
            Ok(info)
        } else {
            self.init_card()
        }
    }

    fn wait_transfer_ready(&mut self, rca: u16) -> Result<(), SdmmcError> {
        // SD R1 error bits [31:19], bit 16 (CSD_OVERWRITE), bit 3 (AKE_SEQ_ERROR).
        const R1_ERROR_BITS: u32 = 0xFDF9_0008;
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut last_r1: Option<u32> = None;
        loop {
            match self.slot.command_blocking(
                13,
                u32::from(rca) << 16,
                ResponseLen::Short,
                true,
                Self::wait_flags(),
            ) {
                Ok(resp) => {
                    let r1 = resp[0];
                    last_r1 = Some(r1);
                    if (r1 & R1_ERROR_BITS) != 0 {
                        esp_println::println!("s3-sdmmc: write error r1=0x{:08x}", r1);
                        return Err(SdmmcError::CardStatus(r1));
                    }
                    let ready_for_data = (r1 & (1 << 8)) != 0;
                    let state = (r1 >> 9) & 0xF;
                    if ready_for_data && state == 4 {
                        return Ok(());
                    }
                }
                Err(err) => {
                    esp_println::println!("s3-sdmmc: cmd13 err={:?} last_r1={:?}", err, last_r1);
                    return Err(SdmmcError::Command(err));
                }
            }
            if Instant::now() >= deadline {
                esp_println::println!("s3-sdmmc: write timeout r1={:?}", last_r1);
                return Err(SdmmcError::WriteTimeout);
            }
            block_for(Duration::from_micros(200));
        }
    }

    fn read_blocks(&mut self, blocks: &mut [Block], start: BlockIdx) -> Result<(), SdmmcError> {
        let info = self.card.ok_or(SdmmcError::NotInitialized)?;
        let start_idx = start.0;
        let end_idx = start_idx
            .checked_add(blocks.len() as u32)
            .ok_or(SdmmcError::OutOfRange)?;
        if end_idx > info.num_blocks {
            return Err(SdmmcError::OutOfRange);
        }
        if blocks.is_empty() {
            return Ok(());
        }

        let mut cur_idx = start_idx;
        for chunk in blocks.chunks_mut(SD_BOUNCE_BLOCKS) {
            let count = chunk.len() as u32;
            let bytes = chunk.len() * Block::LEN;
            let arg = if info.is_sdhc {
                cur_idx
            } else {
                cur_idx
                    .checked_mul(Block::LEN_U32)
                    .ok_or(SdmmcError::OutOfRange)?
            };
            let cmd = if count == 1 { 17 } else { 18 };
            let dma_buf = DmaAlignedMut::new(&mut self.bounce.get_mut().into_inner()[..bytes])
                .map_err(|_| SdmmcError::DmaBuf)?;
            if let Err(err) =
                self.slot
                    .read_blocks_blocking(cmd, arg, dma_buf, Block::LEN as u16, count)
            {
                let _ = self.slot.command_blocking(
                    12,
                    0,
                    ResponseLen::Short,
                    false,
                    CommandFlags {
                        wait_complete: false,
                        stop_abort: true,
                        busy: false,
                    },
                );
                let retry_buf =
                    DmaAlignedMut::new(&mut self.bounce.get_mut().into_inner()[..bytes])
                        .map_err(|_| SdmmcError::DmaBuf)?;
                if let Err(retry_err) =
                    self.slot
                        .read_blocks_blocking(cmd, arg, retry_buf, Block::LEN as u16, count)
                {
                    esp_println::println!(
                        "s3-sdmmc: read cmd={} blk={} cnt={} err={:?} retry={:?}",
                        cmd,
                        cur_idx,
                        count,
                        err,
                        retry_err
                    );
                    self.card = None;
                    return Err(SdmmcError::Command(retry_err));
                }
            }
            let raw = self.bounce.get_mut().into_inner();
            for (i, dst) in chunk.iter_mut().enumerate() {
                let offset = i * Block::LEN;
                dst.contents
                    .copy_from_slice(&raw[offset..offset + Block::LEN]);
            }
            cur_idx += count;
        }
        Ok(())
    }

    fn write_blocks(&mut self, blocks: &[Block], start: BlockIdx) -> Result<(), SdmmcError> {
        let info = self.card.ok_or(SdmmcError::NotInitialized)?;
        let start_idx = start.0;
        let end_idx = start_idx
            .checked_add(blocks.len() as u32)
            .ok_or(SdmmcError::OutOfRange)?;
        if end_idx > info.num_blocks {
            return Err(SdmmcError::OutOfRange);
        }
        if blocks.is_empty() {
            return Ok(());
        }

        let mut cur_idx = start_idx;
        for chunk in blocks.chunks(SD_BOUNCE_BLOCKS) {
            let count = chunk.len() as u32;
            let bytes = chunk.len() * Block::LEN;
            {
                let raw = self.bounce.get_mut().into_inner();
                for (i, src) in chunk.iter().enumerate() {
                    let offset = i * Block::LEN;
                    raw[offset..offset + Block::LEN].copy_from_slice(&src.contents);
                }
            }
            let arg = if info.is_sdhc {
                cur_idx
            } else {
                cur_idx
                    .checked_mul(Block::LEN_U32)
                    .ok_or(SdmmcError::OutOfRange)?
            };
            let cmd = if count == 1 { 24 } else { 25 };
            let dma_buf = DmaAlignedMut::new(&mut self.bounce.get_mut().into_inner()[..bytes])
                .map_err(|_| SdmmcError::DmaBuf)?;
            if let Err(err) =
                self.slot
                    .write_blocks_blocking(cmd, arg, dma_buf, Block::LEN as u16, count)
            {
                esp_println::println!(
                    "s3-sdmmc: write cmd={} blk={} cnt={} err={:?}",
                    cmd,
                    cur_idx,
                    count,
                    err
                );
                self.card = None;
                return Err(SdmmcError::Command(err));
            }
            if let Err(err) = self.wait_transfer_ready(info.rca) {
                self.card = None;
                return Err(err);
            }
            cur_idx += count;
        }
        Ok(())
    }
}

fn parse_csd_blocks(words: [u32; 4]) -> Option<u32> {
    let csd_structure = (words[3] >> 30) & 0x3;
    match csd_structure {
        // CSD v2.0 (SDHC/SDXC)
        1 => {
            let c_size = ((words[2] & 0x3F) << 16) | ((words[1] >> 16) & 0xFFFF);
            c_size.checked_add(1)?.checked_mul(1024)
        }
        // CSD v1.0 (SDSC)
        0 => {
            let read_bl_len = (words[2] >> 16) & 0xF;
            let c_size = ((words[2] & 0x3FF) << 2) | ((words[1] >> 30) & 0x3);
            let c_size_mult = (words[1] >> 15) & 0x7;
            let shift = read_bl_len + c_size_mult + 2;
            if !(9..32).contains(&shift) {
                return None;
            }
            (c_size + 1).checked_shl(shift - 9)
        }
        _ => None,
    }
}

pub struct SdmmcCard<'a>(RefCell<&'a mut SdmmcBus>);

impl BlockDevice for SdmmcCard<'_> {
    type Error = SdmmcError;

    fn read(&self, blocks: &mut [Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        self.0.borrow_mut().read_blocks(blocks, start_block_idx)
    }

    fn write(&self, blocks: &[Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        self.0.borrow_mut().write_blocks(blocks, start_block_idx)
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        let bus = self.0.borrow();
        let info = bus.card.ok_or(SdmmcError::NotInitialized)?;
        Ok(BlockCount(info.num_blocks))
    }
}

impl StorageTransport for SdmmcBus {
    type Device<'a>
        = SdmmcCard<'a>
    where
        Self: 'a;

    fn is_warm(&self) -> bool {
        self.card.is_some()
    }

    fn invalidate_card(&mut self) {
        self.forget_card();
    }

    fn acquire_device(&mut self) -> Result<Self::Device<'_>, SessionError> {
        self.ensure_card()?;
        Ok(SdmmcCard(RefCell::new(self)))
    }
}
