//! Bounded bitmap working set. FAT reads stay with the font-file adapter;
//! incomplete reads never become cache hits.
//!
//! The firmware decides how long a cache lives. Where it is a static, the
//! glyphs one page read are still held for the next.

/// Sized to hold one page's glyphs between pages. A page of prose draws
/// about 55 distinct glyphs of its main style, which the built-in tables
/// put at 1.8 KiB at the Medium size and 2.5 KiB at Large.
#[cfg(not(feature = "device-x3"))]
const ARENA_BYTES: usize = 3072;
#[cfg(not(feature = "device-x3"))]
const SLOTS: usize = 80;
/// The X3 has no static RAM for a resident cache, so its cache lasts one
/// page draw on the stack and keeps the size that suits one.
#[cfg(feature = "device-x3")]
const ARENA_BYTES: usize = 2048;
#[cfg(feature = "device-x3")]
const SLOTS: usize = 32;

#[derive(Clone, Copy)]
struct Entry {
    offset: u32,
    start: u16,
    len: u16,
}

const EMPTY: Entry = Entry {
    offset: 0,
    start: 0,
    len: 0,
};

pub struct BitmapCache {
    identity: u64,
    bytes: [u8; ARENA_BYTES],
    entries: [Entry; SLOTS],
    next_byte: usize,
    next_slot: usize,
}

impl Default for BitmapCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BitmapCache {
    /// Bitmap bytes held at once. A larger glyph is not cached or drawn.
    pub const ARENA_BYTES: usize = ARENA_BYTES;
    /// Glyphs held at once.
    pub const SLOTS: usize = SLOTS;

    pub const fn new() -> Self {
        Self {
            identity: 0,
            bytes: [0; ARENA_BYTES],
            entries: [EMPTY; SLOTS],
            next_byte: 0,
            next_slot: 0,
        }
    }

    pub fn get_or_load(
        &mut self,
        identity: u64,
        offset: u32,
        len: usize,
        load: impl FnOnce(&mut [u8]) -> Option<()>,
    ) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        if len > ARENA_BYTES {
            return None;
        }
        if self.identity != identity {
            self.entries.fill(EMPTY);
            self.next_byte = 0;
            self.next_slot = 0;
            self.identity = identity;
        }
        if let Some(entry) = self
            .entries
            .iter()
            .find(|e| e.offset == offset && usize::from(e.len) == len)
        {
            let start = usize::from(entry.start);
            return Some(&self.bytes[start..start + len]);
        }
        let start = if self.next_byte + len > ARENA_BYTES {
            0
        } else {
            self.next_byte
        };
        let end = start + len;
        // Invalidate before loading: even a failed read may overwrite bytes.
        for entry in &mut self.entries {
            let occupied_start = usize::from(entry.start);
            let occupied_end = occupied_start + usize::from(entry.len);
            if occupied_start < end && start < occupied_end {
                *entry = EMPTY;
            }
        }
        load(&mut self.bytes[start..end])?;
        let slot = self
            .entries
            .iter()
            .position(|e| e.len == 0)
            .unwrap_or(self.next_slot);
        self.entries[slot] = Entry {
            offset,
            start: start as u16,
            len: len as u16,
        };
        self.next_slot = (slot + 1) % SLOTS;
        self.next_byte = end;
        Some(&self.bytes[start..end])
    }
}
