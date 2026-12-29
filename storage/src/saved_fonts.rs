//! What was worked out from the card's TTF and OTF fonts, kept on the card.
//!
//! PSRAM is empty after a deep sleep, and loading a font takes far longer than
//! reading back the widths, kerning and letters a page needs. Each family, size
//! and weight has two files in `/READER/FONTSAVE`. The measures are written once.
//! The letters are written again when there are new ones.
//!
//! Losing a file only costs time. One that is damaged, cut short, for another
//! font or for another copy of the same font is passed over.

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::ControlFlow;

use embedded_sdmmc::{BlockDevice, Directory, Mode, TimeSource};

use crate::card::Card;
use crate::library_sd::open_or_make_dir;

const SAVED_DIR: &str = "FONTSAVE";
/// Raise the digit when a file is laid out or a letter is drawn differently.
const MAGIC: [u8; 4] = *b"CFS2";
const HEADER_BYTES: usize = 36;
const CHECKSUM_AT: usize = 28;
/// More than a file is ever written with.
const MAX_BYTES: usize = 1024 * 1024;
/// Moved to or from the card at once, on the stack, as PSRAM cannot take part.
const PIECE_BYTES: usize = 4096;
/// The most files of other families deleted at once.
const MAX_PRUNED: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Measures = b'M' as isize,
    Letters = b'L' as isize,
}

/// What a file is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    /// The family's, which changes with the fonts in it.
    pub identity: u64,
    /// Changes when a font is copied to the card again. The identity does not,
    /// as it is not made from all of the contents.
    pub copies: u64,
    pub size: u8,
    pub weight: u8,
    /// Letters for a panel with gray differ from those for one without.
    pub gray: bool,
}

impl Key {
    fn file(self, kind: Kind) -> String {
        let Self { size, weight, .. } = self;
        let family = family_part(self.identity);
        alloc::format!("{family}.{}{size}{weight}", kind as u8 as char)
    }

    fn header(self, kind: Kind, body: &[u8]) -> [u8; HEADER_BYTES] {
        let mut header = [0; HEADER_BYTES];
        header[..4].copy_from_slice(&MAGIC);
        header[4..8].copy_from_slice(&[kind as u8, self.size, self.weight, u8::from(self.gray)]);
        header[8..16].copy_from_slice(&self.identity.to_le_bytes());
        header[16..20].copy_from_slice(&(body.len() as u32).to_le_bytes());
        header[20..28].copy_from_slice(&self.copies.to_le_bytes());
        let sum = checksum(&header[..CHECKSUM_AT], body);
        header[CHECKSUM_AT..].copy_from_slice(&sum.to_le_bytes());
        header
    }
}

fn family_part(identity: u64) -> String {
    alloc::format!("{:08X}", identity as u32)
}

/// FNV-1a.
fn checksum(header: &[u8], body: &[u8]) -> u64 {
    let bytes = header.iter().chain(body);
    bytes.fold(0xCBF2_9CE4_8422_2325, |sum, byte| {
        (sum ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}

/// The body of a saved file, or `None` when there is none to use.
#[inline(never)]
pub(crate) fn load(card: &mut impl Card, key: Key, kind: Kind) -> Option<Vec<u8>> {
    let name = key.file(kind);
    let mut piece = [0; PIECE_BYTES];
    let read = card.with_root(|root| {
        let reader = root.open_dir(proto::cache::CACHE_ROOT_DIR).ok()?;
        let folder = reader.open_dir(SAVED_DIR).ok()?;
        let file = folder
            .open_file_in_dir(name.as_str(), Mode::ReadOnly)
            .ok()?;
        let count = file.read(&mut piece).ok()?;
        let (header, mut read) = piece[..count].split_first_chunk::<HEADER_BYTES>()?;
        let header = *header;
        // Not the file's own length, since a shorter save leaves the end of a
        // longer one behind it.
        let length = u32::from_le_bytes(*header[16..].first_chunk()?);
        let length = usize::try_from(length).ok()?;
        let mut body = Vec::new();
        if length > MAX_BYTES || body.try_reserve_exact(length).is_err() {
            return None;
        }
        loop {
            body.extend_from_slice(&read[..read.len().min(length - body.len())]);
            if body.len() == length {
                return Some((header, body));
            }
            let count = file.read(&mut piece).ok()?;
            if count == 0 {
                return None;
            }
            read = &piece[..count];
        }
    });
    let (header, body) = read.ok()??;
    (key.header(kind, &body) == header).then_some(body)
}

/// Writes a file over the last one, in place. A cut leaves a checksum that does
/// not match. The files of families that are not in `current` are deleted.
#[inline(never)]
pub(crate) fn save(
    card: &mut impl Card,
    key: Key,
    kind: Kind,
    body: &[u8],
    current: Option<&[u64]>,
) -> bool {
    if HEADER_BYTES + body.len() > MAX_BYTES {
        return false;
    }
    let header = key.header(kind, body);
    let name = key.file(kind);
    let mut piece = [0; PIECE_BYTES];
    let saved = card.with_root(|root| {
        let reader = root.open_dir(proto::cache::CACHE_ROOT_DIR).ok()?;
        let folder = open_or_make_dir(&reader, SAVED_DIR).ok()?;
        if let Some(current) = current {
            prune(&folder, current);
        }
        let file = folder
            .open_file_in_dir(name.as_str(), Mode::ReadWriteCreateOrAppend)
            .ok()?;
        file.seek_from_start(0).ok()?;
        let mut bytes = header.iter().chain(body).copied();
        loop {
            let mut count = 0;
            for (into, byte) in piece.iter_mut().zip(&mut bytes) {
                *into = byte;
                count += 1;
            }
            if count == 0 {
                break;
            }
            file.write(&piece[..count]).ok()?;
        }
        file.close().ok()
    });
    saved == Ok(Some(()))
}

/// Deletes the files of families that are gone.
fn prune<D, T, const ND: usize, const NF: usize, const NV: usize>(
    folder: &Directory<'_, D, T, ND, NF, NV>,
    current: &[u64],
) where
    D: BlockDevice,
    T: TimeSource,
{
    let current: Vec<String> = current.iter().map(|family| family_part(*family)).collect();
    let mut gone = Vec::new();
    let listed = folder.iterate_dir(|entry| {
        let base = entry.name.base_name();
        // As [`Key::file`] names them.
        let ours = matches!(
            entry.name.extension(),
            [b'M' | b'L', b'0'..=b'9', b'0'..=b'9']
        ) && base.len() == 8
            && base
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'A'..=b'F'));
        if ours && !current.iter().any(|family| family.as_bytes() == base) {
            gone.push(alloc::format!("{}", entry.name));
        }
        if gone.len() == MAX_PRUNED {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    if listed.is_ok() {
        for name in gone {
            let _ = upload_store::remove_file_reclaiming_clusters(folder, &name);
        }
    }
}

/// Reads numbers off the front of a saved body.
pub(crate) struct Fields<'a>(pub &'a [u8]);

impl<'a> Fields<'a> {
    pub fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let (bytes, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(bytes)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.bytes(N)?.try_into().ok()
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.array().map(u8::from_le_bytes)
    }

    pub fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }
}
