use crate::book::{BookId, BookMeta, BookSource, ChapterMeta, CoverStatus};
use crate::text::{FontStyle, TextAlign, TextBlock, TextMode, TextRole};
use heapless::Vec;
use miniz_oxide::inflate::core::decompress_with_limit;
use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_IGNORE_ADLER32, TINFL_FLAG_PARSE_ZLIB_HEADER,
    TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
};
pub use miniz_oxide::inflate::core::DecompressorOxide;
use miniz_oxide::inflate::decompress_slice_iter_to_slice;
use miniz_oxide::inflate::TINFLStatus;

// Upper bound on spine items (one per chapter file). The spine lives in the OPF
// arena, 8 bytes an item plus its href, not on the stack (see `Spine`), so in
// practice the arena's size decides how many fit; this caps the slot table so
// strings always keep room. A spine past either limit sets `spine_truncated`
// rather than silently dropping the tail. One value for firmware and host so a
// host test exercises the same ceiling the device does.
pub const MAX_SPINE_ITEMS: usize = 1024;
pub const MAX_ENTRY_NAME_BYTES: usize = 160;
const ZIP_TAIL_READ_WINDOW: usize = 512;
const ZIP_EOCD_MIN_BYTES: u32 = 22;
const ZIP_EOCD_OVERLAP_BYTES: u32 = ZIP_EOCD_MIN_BYTES - 1;

pub trait ByteStream {
    type Error;

    fn read(&mut self, out: &mut [u8]) -> Result<usize, Self::Error>;
}

pub trait ReadAt {
    type Error;

    fn len(&mut self) -> Result<u32, Self::Error>;
    fn is_empty(&mut self) -> Result<bool, Self::Error> {
        Ok(self.len()? == 0)
    }
    fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<usize, Self::Error>;

    /// Distinguish a deterministic caller-imposed read limit from a card I/O
    /// failure. Readers without a limit keep the normal retryable I/O error.
    fn read_budget_exceeded(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token<'a> {
    Start(&'a str),
    End(&'a str),
    Text(&'a str),
    Cdata(&'a str),
}

pub struct XmlCursor<'a> {
    input: &'a str,
    cursor: usize,
    saw_markup_boundary: bool,
}

impl<'a> XmlCursor<'a> {
    pub const fn new(input: &'a str) -> Self {
        Self {
            input,
            cursor: 0,
            saw_markup_boundary: false,
        }
    }

    fn take_saw_markup_boundary(&mut self) -> bool {
        core::mem::take(&mut self.saw_markup_boundary)
    }

    pub fn next_token(&mut self) -> Option<Token<'a>> {
        while self.cursor < self.input.len() {
            let rest = &self.input[self.cursor..];
            if let Some(after_lt) = rest.strip_prefix('<') {
                if let Some(instruction) = after_lt.strip_prefix('?') {
                    self.cursor += 2 + instruction.find("?>")? + 2;
                    self.saw_markup_boundary = true;
                    continue;
                }
                if let Some(comment) = after_lt.strip_prefix("!--") {
                    let end = comment.find("-->")?;
                    self.cursor += 4 + end + 3; // Opening and closing comment delimiters.
                    self.saw_markup_boundary = true;
                    continue;
                }
                if let Some(cdata) = after_lt.strip_prefix("![CDATA[") {
                    let end = cdata.find("]]>")?;
                    self.cursor += 9 + end + 3;
                    let text = &cdata[..end];
                    if !text.is_empty() {
                        return Some(Token::Cdata(text));
                    }
                    continue;
                }
                let end = tag_end(after_lt)?;
                self.cursor += end + 2;
                let tag = after_lt[..end].trim();
                if tag.starts_with('!') || tag.starts_with('?') {
                    continue;
                }
                if let Some(name) = tag.strip_prefix('/') {
                    return Some(Token::End(name.trim()));
                }
                return Some(Token::Start(tag));
            }

            let end = rest.find('<').unwrap_or(rest.len());
            self.cursor += end;
            let text = &rest[..end];
            if !text.is_empty() {
                return Some(Token::Text(text));
            }
        }
        None
    }
}

/// Where the tag after a `<` ends: the first `>` outside a quoted value, so
/// `title="1 > 0"` stays inside its tag. A declaration or processing
/// instruction ends at its first `>`, because an apostrophe in one is text.
/// Comments never get here: [`XmlCursor::next_token`] skips them through
/// `-->` first.
fn tag_end(after_lt: &str) -> Option<usize> {
    if after_lt.starts_with(['!', '?']) {
        return after_lt.find('>');
    }
    let mut quote = None;
    for (at, byte) in after_lt.bytes().enumerate() {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if byte == b'>' => return Some(at),
            None if matches!(byte, b'"' | b'\'') => quote = Some(byte),
            None => {}
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZipError {
    MissingEndOfCentralDirectory,
    BadCentralDirectory,
    BadLocalHeader,
    EntryNotFound,
    NameTooLong,
    UnsupportedCompression,
    OutputTooSmall,
    Inflate,
    Io,
    /// A bounded reader exhausted its allowed work; retrying cannot help.
    ReadBudgetExceeded,
    EntryBufferTooSmall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZipEntry<'a> {
    pub name: &'a str,
    pub compression_method: u16,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub local_header_offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnedZipEntry {
    pub compression_method: u16,
    pub compressed_size: u32,
    pub uncompressed_size: u32,
    pub local_header_offset: u32,
}

/// How a [`ZipStream`] resolves entry names against the central directory.
#[derive(Clone, Copy)]
enum CentralLookup<'a> {
    /// The whole central directory fit in the tail scratch.
    Cached(&'a [u8]),
    /// One streaming pass built a bounded `(name hash, entry)` index in
    /// the tail scratch. Hash hits are verified against the local file
    /// header before use, so collisions cannot return the wrong entry.
    Indexed { records: &'a [u8], complete: bool },
    /// No acceleration: walk the central directory on storage per lookup.
    Walk,
}

const CENTRAL_INDEX_RECORD_BYTES: usize = 20;
const FNV_OFFSET: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;

fn fnv1a_update(mut hash: u32, bytes: &[u8]) -> u32 {
    for byte in bytes {
        hash ^= *byte as u32;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

pub struct ZipStream<'a, R> {
    reader: R,
    archive_len: u32,
    central_offset: u32,
    central_size: u32,
    entry_count: u16,
    walk_cursor: u32,
    lookup: CentralLookup<'a>,
    /// Whether any entry's name looks like an image, once known: the index
    /// pass learns it as the names stream by, and a walk otherwise.
    image_entries: Option<bool>,
}

pub struct ZipLocalStream<R> {
    reader: R,
    cursor: u32,
    pending_payload_offset: u32,
    pending_payload_remaining: u32,
}

/// The LZ77 window deflate decodes against, which is also the ring the
/// decoded bytes land in. `inflate::core::decompress` requires a power of
/// two, and a match may reach 32 KiB back, so this is the minimum that
/// decodes every legal stream.
pub const INFLATE_WINDOW_BYTES: usize = 32 * 1024;
const INFLATE_WINDOW_MASK: usize = INFLATE_WINDOW_BYTES - 1;
const _: () = assert!(INFLATE_WINDOW_BYTES.is_power_of_two());

/// Decoder window scratch, owned by the caller.
///
/// The current struct is ~32 KiB (the 32 KiB LZ77 window buffer plus a position
/// counter and a borrowed decoder reference). The ~10.5 KiB `DecompressorOxide`
/// decoder state is allocated in a separate static cell and supplied via
/// [`Self::prepare`].
///
/// The shape is dictated by one requirement: **this must be constructible
/// without ever existing as a value on a tight stack.** Historically, when
/// `ZipInflateScratch` held `InflateState` by value, the combined ~43 KB struct
/// was returned by value against a 42 KB stack. That temporary landed on the stack,
/// ran 11 KB past the bottom into `.bss`, and unwrapped `None` on a clock read.
/// Borrowing the scratch moved the allocation, but `ZipInflateScratch::new()`
/// returning a ~21 KB frame by value still relied on LLVM eliding the copy.
///
/// Splitting out `DecompressorOxide` and keeping `ZipInflateScratch::new()` a
/// `const fn` whose value is **all zero bytes** allows `ZipInflateScratch` to be
/// const-initialized directly in `.bss`. Holding `DecompressorOxide` inside by
/// value — even as `Option<DecompressorOxide>` — would cost 43 KB of flash because
/// `None` is not provably all-zero and would force the whole struct into `.data`.
/// Measured, both ways.
///
/// The decoder is therefore borrowed separately, supplied once by [`Self::prepare`].
pub struct ZipInflateScratch {
    /// `None` until [`Self::prepare`] runs. A null reference, so the const
    /// constructor stays all-zero — see the type docs.
    decompressor: Option<&'static mut DecompressorOxide>,
    window: [u8; INFLATE_WINDOW_BYTES],
    /// Total bytes decoded into `window` this stream, unmasked, so the
    /// write position is `window_pos & INFLATE_WINDOW_MASK`.
    window_pos: usize,
}

impl ZipInflateScratch {
    pub const fn new() -> Self {
        Self {
            decompressor: None,
            window: [0; INFLATE_WINDOW_BYTES],
            window_pos: 0,
        }
    }

    /// Adopt the decoder this scratch will use. Must be called before any
    /// entry is decoded; decoding without it fails every entry.
    ///
    /// The decoder is passed in rather than built here because miniz only
    /// constructs it by value at ~10 KB, and the caller knows which stack
    /// can afford that. Firmware initializes a `StaticCell` for it while
    /// setting up its scratch, on a shallow frame — the alternative is that
    /// it lands several frames deep inside the EPUB open chain, the deepest
    /// stack in the system.
    pub fn prepare(&mut self, decompressor: &'static mut DecompressorOxide) {
        self.decompressor = Some(decompressor);
    }

    /// Take the prepared `DecompressorOxide` reference, if one was provided.
    pub fn take_decompressor(&mut self) -> Option<&'static mut DecompressorOxide> {
        self.decompressor.take()
    }

    /// Borrow the decoder and window as separate pieces, with the decoder
    /// reset for a fresh stream. `None` when [`Self::prepare`] never ran.
    ///
    /// The window keeps the previous entry's bytes; [`window_flags`] is what
    /// stops the new stream from reading them, at no per-entry cost.
    fn begin(&mut self) -> Option<(&mut DecompressorOxide, &mut [u8], &mut usize)> {
        let decompressor = self.decompressor.as_deref_mut()?;
        decompressor.init();
        self.window_pos = 0;
        Some((decompressor, &mut self.window, &mut self.window_pos))
    }

    /// Starts a zlib stream of the caller's own over the ring: a PNG's
    /// image data, decoded while no entry is being read. The decoder and
    /// the ring are reset for it, as for an entry. Every entry read resets
    /// them again first, so whatever the stream leaves behind is harmless.
    /// `Err` when [`Self::prepare`] never ran.
    pub fn begin_zlib(&mut self) -> Result<(), ZipError> {
        self.begin().map(|_| ()).ok_or(ZipError::Inflate)
    }

    /// The stream [`Self::begin_zlib`] started, to be fed. `None` when
    /// [`Self::prepare`] never ran.
    pub fn zlib_ring(&mut self) -> Option<ZlibRing<'_>> {
        let decompressor = self.decompressor.as_deref_mut()?;
        Some(ZlibRing {
            decompressor,
            window: &mut self.window,
            window_pos: &mut self.window_pos,
        })
    }
}

/// A zlib stream being inflated through a [`ZipInflateScratch`]'s ring,
/// a bounded step at a time. The ring is the stream's LZ77 window, so the
/// bytes a step produces are a slice of it, which the caller copies out
/// before the next step may overwrite them.
pub struct ZlibRing<'a> {
    decompressor: &'a mut DecompressorOxide,
    window: &'a mut [u8],
    window_pos: &'a mut usize,
}

impl ZlibRing<'_> {
    /// Inflates from `input`, producing at most `out_max` bytes: the
    /// decoder's status, how many input bytes it took, and the bytes it
    /// produced. `more_input` says more of the stream follows; withholding
    /// it on the last call is what turns a cut stream into
    /// [`TINFLStatus::FailedCannotMakeProgress`] rather than a wait. The
    /// zlib header is parsed and the Adler-32 ignored, so a stream the
    /// caller stops reading before its checksum costs nothing extra.
    pub fn inflate(
        &mut self,
        input: &[u8],
        out_max: usize,
        more_input: bool,
    ) -> (TINFLStatus, usize, &[u8]) {
        let out_pos = *self.window_pos & INFLATE_WINDOW_MASK;
        let flags = TINFL_FLAG_PARSE_ZLIB_HEADER
            | TINFL_FLAG_IGNORE_ADLER32
            | window_flags(*self.window_pos)
            | if more_input {
                TINFL_FLAG_HAS_MORE_INPUT
            } else {
                0
            };
        let (status, used, written) = decompress_with_limit(
            self.decompressor,
            input,
            self.window,
            out_pos,
            out_max,
            flags,
        );
        *self.window_pos += written;
        let produced = self.window.get(out_pos..out_pos + written).unwrap_or(&[]);
        (status, used, produced)
    }
}

impl Default for ZipInflateScratch {
    fn default() -> Self {
        Self::new()
    }
}

/// Decode flags that keep one stream from reading another's leftovers.
///
/// The ring is not cleared between entries, so until it has wrapped once,
/// everything at or past `window_pos` is still the *previous* entry's
/// output. Wrapping mode would happily resolve a back-reference into it:
/// miniz only rejects a distance larger than the whole buffer, computes the
/// source with a wrapping subtraction, and a malformed entry whose first
/// operation is a match at distance 32768 therefore copies out — and emits —
/// 32 KiB of the last entry. ZIP deflate has no preset dictionary, so no
/// legitimate stream does that.
///
/// `TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF` makes miniz compare the
/// distance against `out_pos` instead, i.e. against what *this* stream has
/// produced, and fail the stream when it reaches back further. Once the ring
/// has wrapped, every byte within 32 KiB is genuinely this stream's own, and
/// wrapping mode — the only mode that can address it — takes over. The flag
/// is read fresh on each `decompress` call and leaves no state behind, so
/// switching at the wrap is safe.
///
/// This replaces the `FullReset` the old `InflateState` path did, which zeroed
/// a separate 32 KiB dictionary per entry; the point of the caller-owned ring
/// is not to pay that.
const fn window_flags(window_pos: usize) -> u32 {
    if window_pos < INFLATE_WINDOW_BYTES {
        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF
    } else {
        0
    }
}

impl<R> ZipLocalStream<R>
where
    R: ByteStream,
{
    pub const fn new(reader: R) -> Self {
        Self {
            reader,
            cursor: 0,
            pending_payload_offset: 0,
            pending_payload_remaining: 0,
        }
    }

    pub fn find_entry(
        &mut self,
        name: &str,
        header_scratch: &mut [u8; 46],
        name_scratch: &mut [u8],
    ) -> Result<OwnedZipEntry, ZipError> {
        loop {
            read_exact_stream(&mut self.reader, &mut header_scratch[..30])?;
            let signature = read_u32(header_scratch, 0)?;
            if signature == 0x0201_4b50 || signature == 0x0605_4b50 {
                return Err(ZipError::EntryNotFound);
            }
            if signature != 0x0403_4b50 {
                return Err(ZipError::BadLocalHeader);
            }
            let flags = read_u16(header_scratch, 6)?;
            let compression_method = read_u16(header_scratch, 8)?;
            let compressed_size = read_u32(header_scratch, 18)?;
            let uncompressed_size = read_u32(header_scratch, 22)?;
            let name_len = read_u16(header_scratch, 26)? as usize;
            let extra_len = read_u16(header_scratch, 28)? as usize;
            if flags & 0x0008 != 0 {
                return Err(ZipError::UnsupportedCompression);
            }
            if name_len > name_scratch.len() {
                return Err(ZipError::EntryBufferTooSmall);
            }
            read_exact_stream(&mut self.reader, &mut name_scratch[..name_len])?;
            skip_stream(&mut self.reader, extra_len)?;
            let payload_offset = self
                .cursor
                .checked_add(30 + name_len as u32 + extra_len as u32)
                .ok_or(ZipError::BadLocalHeader)?;
            let entry_matches = core::str::from_utf8(&name_scratch[..name_len])
                .map(|entry_name| entry_name == name)
                .unwrap_or(false);
            if entry_matches {
                self.pending_payload_offset = payload_offset;
                self.pending_payload_remaining = compressed_size;
                return Ok(OwnedZipEntry {
                    compression_method,
                    compressed_size,
                    uncompressed_size,
                    local_header_offset: payload_offset,
                });
            }
            skip_stream(&mut self.reader, compressed_size as usize)?;
            self.cursor = payload_offset
                .checked_add(compressed_size)
                .ok_or(ZipError::BadLocalHeader)?;
        }
    }

    pub fn read_entry_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<usize, ZipError> {
        if entry.uncompressed_size as usize > output.len() {
            return Err(ZipError::OutputTooSmall);
        }
        let (len, complete) =
            self.read_entry_prefix_streamed(entry, compressed_scratch, output, inflate_scratch)?;
        if complete {
            Ok(len)
        } else {
            Err(ZipError::OutputTooSmall)
        }
    }

    pub fn read_entry_prefix_streamed(
        &mut self,
        entry: OwnedZipEntry,
        input: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<(usize, bool), ZipError> {
        if entry.local_header_offset != self.pending_payload_offset
            || entry.compressed_size != self.pending_payload_remaining
        {
            return Err(ZipError::BadLocalHeader);
        }
        match entry.compression_method {
            0 => {
                if entry.compressed_size != entry.uncompressed_size {
                    return Err(ZipError::BadLocalHeader);
                }
                let output_len = output.len().min(entry.uncompressed_size as usize);
                read_exact_stream(&mut self.reader, &mut output[..output_len])?;
                self.finish_pending_payload(entry.compressed_size, output_len as u32)?;
                Ok((output_len, output_len == entry.uncompressed_size as usize))
            }
            8 => self.inflate_entry_prefix(entry.compressed_size, input, output, inflate_scratch),
            _ => Err(ZipError::UnsupportedCompression),
        }
    }

    /// Stream a zip entry's uncompressed bytes into a caller-supplied sink.
    /// `output_window` bounds the chunks: it only needs to be large enough to
    /// make forward progress (a few hundred bytes is plenty), and `emit` never
    /// sees a slice longer than it. Stored entries are read through it;
    /// deflated ones are decoded in the inflate scratch's own ring and it caps
    /// how far each decode may run, so no byte is copied through it. Either
    /// way the parser/tokenizer on the other side consumes the chunks
    /// incrementally and never has to materialize the whole entry in RAM.
    pub fn read_entry_to_sink<F>(
        &mut self,
        entry: OwnedZipEntry,
        input: &mut [u8],
        output_window: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        mut emit: F,
    ) -> Result<(), ZipError>
    where
        F: FnMut(&[u8]) -> Result<(), ZipError>,
    {
        // A zero-length window makes no progress on either path: stored
        // entries would loop forever on a zero-byte read.
        if output_window.is_empty() {
            return Err(ZipError::OutputTooSmall);
        }
        if entry.local_header_offset != self.pending_payload_offset
            || entry.compressed_size != self.pending_payload_remaining
        {
            return Err(ZipError::BadLocalHeader);
        }
        match entry.compression_method {
            0 => {
                if entry.compressed_size != entry.uncompressed_size {
                    return Err(ZipError::BadLocalHeader);
                }
                let mut remaining = entry.uncompressed_size as usize;
                while remaining > 0 {
                    let take = remaining.min(output_window.len());
                    read_exact_stream(&mut self.reader, &mut output_window[..take])?;
                    emit(&output_window[..take])?;
                    remaining -= take;
                }
                self.finish_pending_payload(entry.compressed_size, entry.uncompressed_size)
            }
            8 => self.inflate_entry_to_sink(
                entry.compressed_size,
                input,
                output_window.len(),
                inflate_scratch,
                emit,
            ),
            _ => Err(ZipError::UnsupportedCompression),
        }
    }

    fn inflate_entry_to_sink<F>(
        &mut self,
        compressed_size: u32,
        input: &mut [u8],
        emit_limit: usize,
        inflate_scratch: &mut ZipInflateScratch,
        emit: F,
    ) -> Result<(), ZipError>
    where
        F: FnMut(&[u8]) -> Result<(), ZipError>,
    {
        let reader = &mut self.reader;
        let fetched = inflate_chunks_to_sink(
            |_, buf| read_exact_stream(reader, buf),
            compressed_size,
            input,
            emit_limit,
            inflate_scratch,
            emit,
        )?;
        self.finish_pending_payload(compressed_size, fetched)
    }

    fn inflate_entry_prefix(
        &mut self,
        compressed_size: u32,
        input: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<(usize, bool), ZipError> {
        let reader = &mut self.reader;
        let (len, complete, fetched) = inflate_chunks_prefix(
            |_, buf| read_exact_stream(reader, buf),
            compressed_size,
            input,
            output,
            inflate_scratch,
        )?;
        self.finish_pending_payload(compressed_size, fetched)?;
        Ok((len, complete))
    }

    /// Skip whatever part of the pending entry payload was not read from the
    /// underlying stream, then advance the cursor past the entry so the next
    /// `find_entry` starts at a clean local-header boundary.
    fn finish_pending_payload(
        &mut self,
        compressed_size: u32,
        fetched: u32,
    ) -> Result<(), ZipError> {
        skip_stream(
            &mut self.reader,
            compressed_size.saturating_sub(fetched) as usize,
        )?;
        self.cursor = self
            .pending_payload_offset
            .checked_add(compressed_size)
            .ok_or(ZipError::BadLocalHeader)?;
        self.pending_payload_remaining = 0;
        Ok(())
    }
}

impl<'a, R> ZipStream<'a, R>
where
    R: ReadAt,
{
    pub fn new(mut reader: R, tail_scratch: &'a mut [u8]) -> Result<Self, ZipError> {
        let len = reader.len().map_err(|_| ZipError::Io)?;
        if len < ZIP_EOCD_MIN_BYTES || tail_scratch.len() < ZIP_EOCD_MIN_BYTES as usize {
            return Err(ZipError::MissingEndOfCentralDirectory);
        }
        let search_floor = len.saturating_sub(tail_scratch.len() as u32);
        let read_window = tail_scratch.len().min(ZIP_TAIL_READ_WINDOW);
        let mut chunk_end = len;
        let (entry_count, central_size, central_offset) = loop {
            let available = chunk_end.saturating_sub(search_floor) as usize;
            let chunk_len = available.min(read_window);
            if chunk_len < ZIP_EOCD_MIN_BYTES as usize {
                return Err(ZipError::MissingEndOfCentralDirectory);
            }
            let chunk_start = chunk_end - chunk_len as u32;
            let chunk = &mut tail_scratch[..chunk_len];
            read_exact_at(&mut reader, chunk_start, chunk)?;
            if let Some(eocd) = find_eocd(chunk) {
                let entry_count = read_u16(chunk, eocd + 10)?;
                let central_size = read_u32(chunk, eocd + 12)?;
                let central_offset = read_u32(chunk, eocd + 16)?;
                // The directory sits before its end record. Anything else is
                // a damaged file. Reading at the directory's offset fails
                // with an I/O error, which callers retry as a card fault.
                let eocd_at = chunk_start + eocd as u32;
                if central_offset
                    .checked_add(central_size)
                    .is_none_or(|end| end > eocd_at)
                {
                    return Err(ZipError::BadCentralDirectory);
                }
                break (entry_count, central_size, central_offset);
            }
            if chunk_start == search_floor {
                return Err(ZipError::MissingEndOfCentralDirectory);
            }
            chunk_end = chunk_start + ZIP_EOCD_OVERLAP_BYTES;
        };
        let mut image_entries = None;
        let lookup = if central_size as usize <= tail_scratch.len() {
            let central = &mut tail_scratch[..central_size as usize];
            read_exact_at(&mut reader, central_offset, central)?;
            CentralLookup::Cached(&central[..])
        } else {
            match build_central_index(&mut reader, central_offset, entry_count, tail_scratch) {
                Ok(index) => {
                    // An image among the indexed names settles it; without
                    // one, only an index of every entry rules images out.
                    image_entries = (index.images || index.complete).then_some(index.images);
                    CentralLookup::Indexed {
                        records: index.records,
                        complete: index.complete,
                    }
                }
                Err(_) => CentralLookup::Walk,
            }
        };
        Ok(Self {
            reader,
            archive_len: len,
            central_offset,
            central_size,
            entry_count,
            walk_cursor: central_offset,
            lookup,
            image_entries,
        })
    }

    /// Calls `visit` with each central-directory entry, in order, until it
    /// returns false. A directory the tail scratch caches is walked in RAM;
    /// otherwise it streams from storage through `buf`, a run of entries
    /// per read. An entry whose header and name do not fit `buf` together,
    /// or whose name is not UTF-8, is passed over: nothing could look it up
    /// by name either.
    pub fn for_each_entry(
        &mut self,
        buf: &mut [u8],
        visit: &mut dyn FnMut(&ZipEntry<'_>) -> bool,
    ) -> Result<(), ZipError> {
        if let CentralLookup::Cached(central) = self.lookup {
            let mut cursor = 0usize;
            for _ in 0..self.entry_count {
                let header = CentralHeader::parse(central.get(cursor..).unwrap_or(&[]))?;
                let name_at = cursor + CENTRAL_HEADER_BYTES;
                let name = central
                    .get(name_at..name_at + header.name_len)
                    .ok_or(ZipError::BadCentralDirectory)?;
                if let Ok(name) = core::str::from_utf8(name) {
                    if !visit(&header.entry(name)) {
                        return Ok(());
                    }
                }
                cursor = usize::try_from(header.next(cursor as u32)?)
                    .map_err(|_| ZipError::BadCentralDirectory)?;
            }
            return Ok(());
        }
        let end = self.reader.len().map_err(|_| ZipError::Io)?;
        let mut window = CentralWindow { at: 0, held: 0 };
        let mut cursor = self.central_offset;
        for _ in 0..self.entry_count {
            if !window.cover(&mut self.reader, buf, end, cursor, CENTRAL_HEADER_BYTES)? {
                return Err(ZipError::BadCentralDirectory);
            }
            let header = CentralHeader::parse(window.bytes(buf, cursor))?;
            let named = CENTRAL_HEADER_BYTES + header.name_len;
            if window.cover(&mut self.reader, buf, end, cursor, named)? {
                let name = window
                    .bytes(buf, cursor)
                    .get(CENTRAL_HEADER_BYTES..named)
                    .ok_or(ZipError::BadCentralDirectory)?;
                if let Ok(name) = core::str::from_utf8(name) {
                    if !visit(&header.entry(name)) {
                        return Ok(());
                    }
                }
            }
            cursor = header.next(cursor)?;
        }
        Ok(())
    }

    /// Whether any entry's name looks like an image
    /// ([`crate::image::index::is_image_path`]). Known without a read when
    /// the directory is cached, or when the index pass saw every name (or
    /// an image) on the way; otherwise the directory is walked through
    /// `buf` once, and the answer kept.
    pub fn has_image_entries(&mut self, buf: &mut [u8]) -> Result<bool, ZipError> {
        if let Some(known) = self.image_entries {
            return Ok(known);
        }
        let mut found = false;
        self.for_each_entry(buf, &mut |entry| {
            found = crate::image::index::is_image_path(entry.name);
            !found
        })?;
        self.image_entries = Some(found);
        Ok(found)
    }

    /// Reads the start of an entry found by its stored local-header offset
    /// rather than by name, as an image probe does, handing `visitor` its
    /// bytes from the first until it has what it needs or the entry ends.
    /// A stored entry is read a piece of `input` at a time, and what the
    /// visitor would pass over unread ([`EntryVisitor::skippable`]) is not
    /// read at all. A deflated one is inflated in the scratch's ring and
    /// handed over in pieces no longer than `output`, its compressed bytes
    /// a piece of `input` at a time, and what the visitor passes over is
    /// inflated and dropped. Either way no more than `cap` bytes of the
    /// entry are read, nor, from a deflated one, inflated: a stream of a
    /// few KB can inflate to hundreds of MB.
    ///
    /// Only a failed read comes back as [`ZipError::Io`], which is worth
    /// retrying. Anything wrong with the archive itself is another error,
    /// the same every time: a local header that is missing, lies past the
    /// archive's end (checked against its length, so it never reads as a
    /// failed read), or names another entry (`is_name` says, given the
    /// header's name, which must fit `input`), data past the end, an
    /// unknown method, or a stream that does not inflate, or that reaches
    /// `cap` (read or inflated) before the visitor has what it needs. A
    /// stored entry that reaches `cap` first just ends, and the visitor
    /// judges what it has.
    #[expect(clippy::too_many_arguments)] // Entry metadata, name predicate, caller-owned buffers, cap, and visitor.
    pub fn visit_entry_start(
        &mut self,
        entry: OwnedZipEntry,
        is_name: &mut dyn FnMut(&[u8]) -> bool,
        input: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        cap: u32,
        visitor: &mut dyn EntryVisitor,
    ) -> Result<(), ZipError> {
        let payload = entry_payload_at(&mut self.reader, entry, input, is_name)?;
        match entry.compression_method {
            0 => {
                if entry.compressed_size != entry.uncompressed_size {
                    return Err(ZipError::BadLocalHeader);
                }
                let size = entry.uncompressed_size;
                let (mut at, mut read) = (0u32, 0u32);
                while at < size && read < cap && !input.is_empty() {
                    let len = (size - at).min(cap - read).min(input.len() as u32);
                    let piece = input.get_mut(..len as usize).ok_or(ZipError::Io)?;
                    read_exact_at(&mut self.reader, payload + at, piece)?;
                    at += len;
                    read += len;
                    if !visitor.take(piece) {
                        return Ok(());
                    }
                    let skip = visitor.skippable().min(size - at);
                    if skip > 0 {
                        at += skip;
                        visitor.skip(skip);
                    }
                }
                Ok(())
            }
            8 => {
                let reader = &mut self.reader;
                let mut stopped = false;
                let mut inflated_len = 0u32;
                let inflated = inflate_chunks_to_sink(
                    |fetched, buf| read_exact_at(reader, payload + fetched, buf),
                    entry.compressed_size.min(cap),
                    input,
                    output.len(),
                    inflate_scratch,
                    |chunk| {
                        if !visitor.take(chunk) {
                            stopped = true;
                            return Err(ZipError::OutputTooSmall);
                        }
                        inflated_len = inflated_len.saturating_add(chunk.len() as u32);
                        if inflated_len >= cap {
                            // Inflated as far as a probe may go, still
                            // wanting more: the visitor has failed.
                            return Err(ZipError::OutputTooSmall);
                        }
                        Ok(())
                    },
                );
                if stopped {
                    return Ok(());
                }
                inflated.map(|_| ())
            }
            _ => Err(ZipError::UnsupportedCompression),
        }
    }

    pub fn find_entry(
        &mut self,
        name: &str,
        header_scratch: &mut [u8; 46],
        name_scratch: &mut [u8],
    ) -> Result<OwnedZipEntry, ZipError> {
        match self.lookup {
            CentralLookup::Cached(central) => {
                find_entry_in_central_cache(central, self.entry_count, name)
            }
            CentralLookup::Indexed { records, complete } => {
                let hash = fnv1a_update(FNV_OFFSET, name.as_bytes());
                let mut unverified_hit = false;
                for record in records.as_chunks::<CENTRAL_INDEX_RECORD_BYTES>().0 {
                    if read_u32(record, 0)? != hash {
                        continue;
                    }
                    let entry = OwnedZipEntry {
                        compression_method: read_u16(record, 16)?,
                        compressed_size: read_u32(record, 8)?,
                        uncompressed_size: read_u32(record, 12)?,
                        local_header_offset: read_u32(record, 4)?,
                    };
                    if self.local_name_matches(
                        entry.local_header_offset,
                        name,
                        header_scratch,
                        name_scratch,
                    )? {
                        return Ok(entry);
                    }
                    unverified_hit = true;
                }
                if complete && !unverified_hit {
                    Err(ZipError::EntryNotFound)
                } else {
                    // Either the index holds only a prefix of the central
                    // directory, or a hash hit failed local-header
                    // verification (possible with central/local name
                    // mismatches); the walk stays authoritative.
                    self.find_entry_by_walk(name, header_scratch, name_scratch)
                }
            }
            CentralLookup::Walk => self.find_entry_by_walk(name, header_scratch, name_scratch),
        }
    }

    fn find_entry_by_walk(
        &mut self,
        name: &str,
        header_scratch: &mut [u8; 46],
        name_scratch: &mut [u8],
    ) -> Result<OwnedZipEntry, ZipError> {
        let central_end = self
            .central_offset
            .checked_add(self.central_size)
            .ok_or(ZipError::BadCentralDirectory)?;
        let mut cursor = self.walk_cursor;
        for _ in 0..self.entry_count {
            if cursor >= central_end {
                cursor = self.central_offset;
            }
            read_exact_at(&mut self.reader, cursor, header_scratch)?;
            if read_u32(header_scratch, 0)? != 0x0201_4b50 {
                return Err(ZipError::BadCentralDirectory);
            }
            let compression_method = read_u16(header_scratch, 10)?;
            let compressed_size = read_u32(header_scratch, 20)?;
            let uncompressed_size = read_u32(header_scratch, 24)?;
            let name_len = read_u16(header_scratch, 28)? as usize;
            let extra_len = read_u16(header_scratch, 30)? as u32;
            let comment_len = read_u16(header_scratch, 32)? as u32;
            let local_header_offset = read_u32(header_scratch, 42)?;
            if name_len > name_scratch.len() {
                return Err(ZipError::EntryBufferTooSmall);
            }
            let next_cursor = cursor
                .checked_add(46 + name_len as u32 + extra_len + comment_len)
                .ok_or(ZipError::BadCentralDirectory)?;
            read_exact_at(&mut self.reader, cursor + 46, &mut name_scratch[..name_len])?;
            if core::str::from_utf8(&name_scratch[..name_len])
                .map(|entry_name| entry_name == name)
                .unwrap_or(false)
            {
                self.walk_cursor = next_cursor;
                return Ok(OwnedZipEntry {
                    compression_method,
                    compressed_size,
                    uncompressed_size,
                    local_header_offset,
                });
            }
            cursor = next_cursor;
        }
        Err(ZipError::EntryNotFound)
    }

    fn local_name_matches(
        &mut self,
        local_header_offset: u32,
        name: &str,
        header_scratch: &mut [u8; 46],
        name_scratch: &mut [u8],
    ) -> Result<bool, ZipError> {
        let name_at = local_header_offset
            .checked_add(30)
            .filter(|&end| end <= self.archive_len)
            .ok_or(ZipError::BadLocalHeader)?;
        let header = &mut header_scratch[..30];
        read_exact_at(&mut self.reader, local_header_offset, header)?;
        if read_u32(header, 0)? != 0x0403_4b50 {
            return Err(ZipError::BadLocalHeader);
        }
        let name_len = read_u16(header, 26)? as usize;
        if name_len != name.len() || name_len > name_scratch.len() {
            return Ok(false);
        }
        if name_at
            .checked_add(name_len as u32)
            .is_none_or(|end| end > self.archive_len)
        {
            return Err(ZipError::BadLocalHeader);
        }
        read_exact_at(&mut self.reader, name_at, &mut name_scratch[..name_len])?;
        Ok(&name_scratch[..name_len] == name.as_bytes())
    }

    pub fn read_entry(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
    ) -> Result<usize, ZipError> {
        if entry.compressed_size as usize > compressed_scratch.len() {
            return Err(ZipError::OutputTooSmall);
        }
        if entry.uncompressed_size as usize > output.len() {
            return Err(ZipError::OutputTooSmall);
        }
        let payload_offset = self.entry_payload_offset(entry)?;
        let compressed = &mut compressed_scratch[..entry.compressed_size as usize];
        read_exact_at(&mut self.reader, payload_offset, compressed)?;
        match entry.compression_method {
            0 => {
                if output.len() < compressed.len() {
                    return Err(ZipError::OutputTooSmall);
                }
                output[..compressed.len()].copy_from_slice(compressed);
                Ok(compressed.len())
            }
            8 => decompress_slice_iter_to_slice(
                output,
                core::iter::once(&compressed[..]),
                false,
                true,
            )
            .map_err(|_| ZipError::Inflate),
            _ => Err(ZipError::UnsupportedCompression),
        }
    }

    pub fn read_entry_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<usize, ZipError> {
        if entry.uncompressed_size as usize > output.len() {
            return Err(ZipError::OutputTooSmall);
        }
        let (len, complete) =
            self.read_entry_prefix_streamed(entry, compressed_scratch, output, inflate_scratch)?;
        if complete {
            Ok(len)
        } else {
            Err(ZipError::OutputTooSmall)
        }
    }

    pub fn read_entry_prefix_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<(usize, bool), ZipError> {
        let payload_offset = self.entry_payload_offset(entry)?;
        match entry.compression_method {
            0 => {
                if entry.compressed_size != entry.uncompressed_size {
                    return Err(ZipError::BadLocalHeader);
                }
                let output_len = output.len().min(entry.uncompressed_size as usize);
                read_exact_at(&mut self.reader, payload_offset, &mut output[..output_len])?;
                Ok((output_len, output_len == entry.uncompressed_size as usize))
            }
            8 => self.inflate_entry_prefix(
                payload_offset,
                entry.compressed_size,
                compressed_scratch,
                output,
                inflate_scratch,
            ),
            _ => Err(ZipError::UnsupportedCompression),
        }
    }

    /// Random-access counterpart to [`ZipLocalStream::read_entry_to_sink`].
    /// Inflates a zip entry chunk-by-chunk and forwards each chunk to `emit`
    /// without ever holding the full entry in RAM.
    pub fn read_entry_to_sink<F>(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output_window: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        mut emit: F,
    ) -> Result<(), ZipError>
    where
        F: FnMut(&[u8]) -> Result<(), ZipError>,
    {
        // See `ZipLocalStream::read_entry_to_sink` for why zero is rejected.
        if output_window.is_empty() {
            return Err(ZipError::OutputTooSmall);
        }
        let payload_offset = self.entry_payload_offset(entry)?;
        match entry.compression_method {
            0 => {
                let total = entry.uncompressed_size as usize;
                let mut written = 0usize;
                while written < total {
                    let take = (total - written).min(output_window.len());
                    read_exact_at(
                        &mut self.reader,
                        payload_offset + written as u32,
                        &mut output_window[..take],
                    )?;
                    emit(&output_window[..take])?;
                    written += take;
                }
                Ok(())
            }
            8 => self.inflate_entry_to_sink(
                payload_offset,
                entry.compressed_size,
                compressed_scratch,
                output_window.len(),
                inflate_scratch,
                emit,
            ),
            _ => Err(ZipError::UnsupportedCompression),
        }
    }

    fn inflate_entry_to_sink<F>(
        &mut self,
        payload_offset: u32,
        compressed_size: u32,
        input: &mut [u8],
        emit_limit: usize,
        inflate_scratch: &mut ZipInflateScratch,
        emit: F,
    ) -> Result<(), ZipError>
    where
        F: FnMut(&[u8]) -> Result<(), ZipError>,
    {
        let reader = &mut self.reader;
        inflate_chunks_to_sink(
            |fetched, buf| read_exact_at(reader, payload_offset + fetched, buf),
            compressed_size,
            input,
            emit_limit,
            inflate_scratch,
            emit,
        )
        .map(|_| ())
    }

    fn inflate_entry_prefix(
        &mut self,
        payload_offset: u32,
        compressed_size: u32,
        input: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<(usize, bool), ZipError> {
        let reader = &mut self.reader;
        inflate_chunks_prefix(
            |fetched, buf| read_exact_at(reader, payload_offset + fetched, buf),
            compressed_size,
            input,
            output,
            inflate_scratch,
        )
        .map(|(len, complete, _)| (len, complete))
    }

    /// Reader handle, so callers can adjust caller-owned read budgets around
    /// optional phases without closing the archive.
    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    fn entry_payload_offset(&mut self, entry: OwnedZipEntry) -> Result<u32, ZipError> {
        if entry
            .local_header_offset
            .checked_add(30)
            .is_none_or(|end| end > self.archive_len)
        {
            return Err(ZipError::BadLocalHeader);
        }
        let mut header = [0u8; 30];
        read_exact_at(&mut self.reader, entry.local_header_offset, &mut header)?;
        if read_u32(&header, 0)? != 0x0403_4b50 {
            return Err(ZipError::BadLocalHeader);
        }
        let name_len = read_u16(&header, 26)? as u32;
        let extra_len = read_u16(&header, 28)? as u32;
        let payload_offset = entry
            .local_header_offset
            .checked_add(30 + name_len + extra_len)
            .ok_or(ZipError::BadLocalHeader)?;
        let payload_len = if entry.compression_method == 0 {
            if entry.compressed_size != entry.uncompressed_size {
                return Err(ZipError::BadLocalHeader);
            }
            entry.uncompressed_size
        } else {
            entry.compressed_size
        };
        if payload_offset
            .checked_add(payload_len)
            .is_none_or(|end| end > self.archive_len)
        {
            return Err(ZipError::BadLocalHeader);
        }
        Ok(payload_offset)
    }
}

/// Narrow zip-entry interface shared by the EPUB loaders: find an entry by
/// name, then read it whole, as a bounded prefix, or streamed into a sink.
/// Both zip front-ends implement it so cache-building code does not care
/// whether compressed bytes come from random-access or forward-only storage.
pub trait EpubZipOps {
    /// Forward-only readers cannot revisit an entry once it has been passed.
    fn is_forward_only(&self) -> bool {
        false
    }

    fn find_entry(
        &mut self,
        name: &str,
        header_scratch: &mut [u8; 46],
        name_scratch: &mut [u8],
    ) -> Result<OwnedZipEntry, ZipError>;

    fn read_entry_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<usize, ZipError>;

    fn read_entry_prefix_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<(usize, bool), ZipError>;

    fn read_entry_to_sink(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output_window: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        emit: &mut dyn FnMut(&[u8]) -> Result<(), ZipError>,
    ) -> Result<(), ZipError>;

    /// Visits the central directory's entries; see
    /// [`ZipStream::for_each_entry`]. A forward-only reader cannot go back
    /// to the directory, and visits none.
    fn for_each_entry(
        &mut self,
        buf: &mut [u8],
        visit: &mut dyn FnMut(&ZipEntry<'_>) -> bool,
    ) -> Result<(), ZipError> {
        let _ = (buf, visit);
        Ok(())
    }

    /// Whether the archive has image entries; see
    /// [`ZipStream::has_image_entries`]. A forward-only reader says no: an
    /// image is read back by its offset, which it cannot do.
    fn has_image_entries(&mut self, buf: &mut [u8]) -> Result<bool, ZipError> {
        let _ = buf;
        Ok(false)
    }

    /// Reads the start of an entry by its stored offset; see
    /// [`ZipStream::visit_entry_start`]. A forward-only reader cannot go
    /// back, and finds nothing there.
    #[expect(clippy::too_many_arguments)] // Trait method matching ZipStream::visit_entry_start.
    fn visit_entry_start(
        &mut self,
        entry: OwnedZipEntry,
        is_name: &mut dyn FnMut(&[u8]) -> bool,
        input: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        cap: u32,
        visitor: &mut dyn EntryVisitor,
    ) -> Result<(), ZipError> {
        let _ = (entry, is_name, input, output, inflate_scratch, cap, visitor);
        Err(ZipError::EntryNotFound)
    }
}

/// Takes an entry's bytes from its start, as
/// [`ZipStream::visit_entry_start`] reads them.
pub trait EntryVisitor {
    /// Takes the entry's next bytes; false once it needs no more.
    fn take(&mut self, bytes: &[u8]) -> bool;

    /// How many of the bytes right after those taken it would pass over
    /// unread. A reader that can seek does not read them, and says so with
    /// [`EntryVisitor::skip`].
    fn skippable(&self) -> u32 {
        0
    }

    /// The reader passed over `n` bytes, at most what
    /// [`EntryVisitor::skippable`] said.
    fn skip(&mut self, n: u32) {
        let _ = n;
    }
}

impl<R> EpubZipOps for ZipStream<'_, R>
where
    R: ReadAt,
{
    fn find_entry(
        &mut self,
        name: &str,
        header_scratch: &mut [u8; 46],
        name_scratch: &mut [u8],
    ) -> Result<OwnedZipEntry, ZipError> {
        ZipStream::find_entry(self, name, header_scratch, name_scratch)
    }

    fn read_entry_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<usize, ZipError> {
        ZipStream::read_entry_streamed(self, entry, compressed_scratch, output, inflate_scratch)
    }

    fn read_entry_prefix_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<(usize, bool), ZipError> {
        ZipStream::read_entry_prefix_streamed(
            self,
            entry,
            compressed_scratch,
            output,
            inflate_scratch,
        )
    }

    fn read_entry_to_sink(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output_window: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        emit: &mut dyn FnMut(&[u8]) -> Result<(), ZipError>,
    ) -> Result<(), ZipError> {
        ZipStream::read_entry_to_sink(
            self,
            entry,
            compressed_scratch,
            output_window,
            inflate_scratch,
            emit,
        )
    }

    fn for_each_entry(
        &mut self,
        buf: &mut [u8],
        visit: &mut dyn FnMut(&ZipEntry<'_>) -> bool,
    ) -> Result<(), ZipError> {
        ZipStream::for_each_entry(self, buf, visit)
    }

    fn has_image_entries(&mut self, buf: &mut [u8]) -> Result<bool, ZipError> {
        ZipStream::has_image_entries(self, buf)
    }

    fn visit_entry_start(
        &mut self,
        entry: OwnedZipEntry,
        is_name: &mut dyn FnMut(&[u8]) -> bool,
        input: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        cap: u32,
        visitor: &mut dyn EntryVisitor,
    ) -> Result<(), ZipError> {
        ZipStream::visit_entry_start(
            self,
            entry,
            is_name,
            input,
            output,
            inflate_scratch,
            cap,
            visitor,
        )
    }
}

impl<R> EpubZipOps for ZipLocalStream<R>
where
    R: ByteStream,
{
    fn is_forward_only(&self) -> bool {
        true
    }

    fn find_entry(
        &mut self,
        name: &str,
        header_scratch: &mut [u8; 46],
        name_scratch: &mut [u8],
    ) -> Result<OwnedZipEntry, ZipError> {
        ZipLocalStream::find_entry(self, name, header_scratch, name_scratch)
    }

    fn read_entry_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<usize, ZipError> {
        ZipLocalStream::read_entry_streamed(
            self,
            entry,
            compressed_scratch,
            output,
            inflate_scratch,
        )
    }

    fn read_entry_prefix_streamed(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
    ) -> Result<(usize, bool), ZipError> {
        ZipLocalStream::read_entry_prefix_streamed(
            self,
            entry,
            compressed_scratch,
            output,
            inflate_scratch,
        )
    }

    fn read_entry_to_sink(
        &mut self,
        entry: OwnedZipEntry,
        compressed_scratch: &mut [u8],
        output_window: &mut [u8],
        inflate_scratch: &mut ZipInflateScratch,
        emit: &mut dyn FnMut(&[u8]) -> Result<(), ZipError>,
    ) -> Result<(), ZipError> {
        ZipLocalStream::read_entry_to_sink(
            self,
            entry,
            compressed_scratch,
            output_window,
            inflate_scratch,
            emit,
        )
    }
}

/// Streaming inflate engine shared by both zip front-ends.
///
/// `fetch` fills `buf` with compressed payload bytes starting at the given
/// payload-relative offset; the engine only moves forward, so sequential
/// readers can ignore the offset.
///
/// Decoding runs through `inflate::core::decompress`, whose output buffer
/// *is* the LZ77 window: a power-of-two ring the decoder both writes to and
/// resolves back-references against. That is why the scratch owns a 32 KiB
/// ring rather than decoding into the caller's buffer — the caller's buffers
/// run 4-24 KB, well under the 32 KiB a match may reach back, so they cannot
/// serve as the window.
///
/// A decoded run is therefore always one contiguous slice of the ring,
/// never a wrapped pair: the decoder clamps its own write limit to the end
/// of the slice it is given, so a single call stops at the ring's physical
/// end and the next resumes at zero. The engine relies on that — it hands
/// `emit` a plain `&window[out_pos..]` subslice.
///
/// `emit_limit` caps how much one call may decode, and so bounds every slice
/// `emit` sees. The ring stays a full 32 KiB behind it: that is what lets a
/// match reach 32 KiB back while the caller still gets its chunks in the size
/// it asked for.
///
/// Returns the number of compressed bytes fetched, which sequential callers
/// use to restore their cursor.
fn inflate_chunks_to_sink<F, E>(
    mut fetch: F,
    compressed_size: u32,
    input: &mut [u8],
    emit_limit: usize,
    inflate_scratch: &mut ZipInflateScratch,
    mut emit: E,
) -> Result<u32, ZipError>
where
    F: FnMut(u32, &mut [u8]) -> Result<(), ZipError>,
    E: FnMut(&[u8]) -> Result<(), ZipError>,
{
    if input.is_empty() || emit_limit == 0 {
        return Err(ZipError::OutputTooSmall);
    }
    if compressed_size == 0 {
        return Ok(0);
    }
    // A scratch nobody prepared has no decoder; see `ZipInflateScratch`.
    let (decompressor, window, window_pos) = inflate_scratch.begin().ok_or(ZipError::Inflate)?;

    let mut compressed_read = 0u32;
    loop {
        let input_len = input
            .len()
            .min((compressed_size - compressed_read) as usize);
        if input_len > 0 {
            fetch(compressed_read, &mut input[..input_len])?;
            compressed_read += input_len as u32;
        }
        // Withholding this flag on the final chunk is what turns a truncated
        // stream into an error instead of a wait for input that never comes.
        let input_flags = if compressed_read < compressed_size {
            TINFL_FLAG_HAS_MORE_INPUT
        } else {
            0
        };
        let mut consumed = 0usize;
        loop {
            let out_pos = *window_pos & INFLATE_WINDOW_MASK;
            let (status, used, written) = decompress_with_limit(
                decompressor,
                &input[consumed..input_len],
                window,
                out_pos,
                emit_limit,
                input_flags | window_flags(*window_pos),
            );
            consumed += used;
            if written > 0 {
                emit(&window[out_pos..out_pos + written])?;
                *window_pos += written;
            }
            match status {
                TINFLStatus::Done => return Ok(compressed_read),
                // The emit limit was reached, or this call hit the ring's
                // end: go again at the advanced (possibly wrapped) position.
                TINFLStatus::HasMoreOutput => {
                    if used == 0 && written == 0 {
                        return Err(ZipError::Inflate);
                    }
                }
                TINFLStatus::NeedsMoreInput => break,
                _ => return Err(ZipError::Inflate),
            }
        }
        if compressed_read == compressed_size {
            // Only reachable if the decoder asked for input on the chunk that
            // carried the last byte, which it cannot: the flag was withheld.
            return Err(ZipError::Inflate);
        }
    }
}

/// Prefix variant of [`inflate_chunks_to_sink`]: decodes into `output` until
/// it fills, returning the decoded length, whether the whole entry fit, and
/// the number of compressed bytes fetched.
///
/// Where the sink variant limits each decode to the caller's chunk size, this
/// one limits it to the space left in `output`, so the ring never runs ahead
/// of what has been copied out of it. The ring stays a full 32 KiB regardless,
/// which is what lets a match reach further back than `output` is long.
fn inflate_chunks_prefix<F>(
    mut fetch: F,
    compressed_size: u32,
    input: &mut [u8],
    output: &mut [u8],
    inflate_scratch: &mut ZipInflateScratch,
) -> Result<(usize, bool, u32), ZipError>
where
    F: FnMut(u32, &mut [u8]) -> Result<(), ZipError>,
{
    if input.is_empty() || output.is_empty() {
        return Err(ZipError::OutputTooSmall);
    }
    if compressed_size == 0 {
        return Ok((0, true, 0));
    }
    let (decompressor, window, window_pos) = inflate_scratch.begin().ok_or(ZipError::Inflate)?;

    let mut compressed_read = 0u32;
    let mut output_pos = 0usize;
    loop {
        let input_len = input
            .len()
            .min((compressed_size - compressed_read) as usize);
        if input_len > 0 {
            fetch(compressed_read, &mut input[..input_len])?;
            compressed_read += input_len as u32;
        }
        let input_flags = if compressed_read < compressed_size {
            TINFL_FLAG_HAS_MORE_INPUT
        } else {
            0
        };
        let mut consumed = 0usize;
        loop {
            if output_pos == output.len() {
                // The entry holds more than the prefix can take. Asking for
                // another byte here would cap `out_max` at zero and spin.
                return Ok((output_pos, false, compressed_read));
            }
            let out_pos = *window_pos & INFLATE_WINDOW_MASK;
            let out_max = (INFLATE_WINDOW_BYTES - out_pos).min(output.len() - output_pos);
            let (status, used, written) = decompress_with_limit(
                decompressor,
                &input[consumed..input_len],
                window,
                out_pos,
                out_max,
                input_flags | window_flags(*window_pos),
            );
            consumed += used;
            if written > 0 {
                output[output_pos..output_pos + written]
                    .copy_from_slice(&window[out_pos..out_pos + written]);
                output_pos += written;
                *window_pos += written;
            }
            match status {
                TINFLStatus::Done => return Ok((output_pos, true, compressed_read)),
                TINFLStatus::HasMoreOutput => {
                    if used == 0 && written == 0 && output_pos < output.len() {
                        return Err(ZipError::Inflate);
                    }
                }
                TINFLStatus::NeedsMoreInput => break,
                _ => return Err(ZipError::Inflate),
            }
        }
        if compressed_read == compressed_size {
            return Err(ZipError::Inflate);
        }
    }
}

/// Where an entry found by its stored local-header offset starts its data,
/// once the local header checks out: present, inside the archive with all
/// of its data, and naming the entry (`is_name` says, given the header's
/// name, read into `name`, which must hold it).
///
/// Only a failed read comes back as [`ZipError::Io`], which is worth
/// retrying. A header that is missing, lies past the archive's end
/// (checked against its length, so it never reads as a failed read), or
/// names another entry is [`ZipError::BadLocalHeader`], the same every
/// time. An image is read this way, by the offset its index entry keeps.
pub fn entry_payload_at<R: ReadAt>(
    reader: &mut R,
    entry: OwnedZipEntry,
    name: &mut [u8],
    is_name: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<u32, ZipError> {
    let end = reader.len().map_err(|_| ZipError::Io)?;
    let within = |offset: u32, len: u32| offset.checked_add(len).filter(|&last| last <= end);
    let name_at = within(entry.local_header_offset, 30).ok_or(ZipError::BadLocalHeader)?;
    let mut header = [0u8; 30];
    read_exact_at(reader, entry.local_header_offset, &mut header)?;
    if read_u32(&header, 0)? != 0x0403_4b50 {
        return Err(ZipError::BadLocalHeader);
    }
    let name_len = read_u16(&header, 26)? as usize;
    let extra_len = u32::from(read_u16(&header, 28)?);
    let name = name.get_mut(..name_len).ok_or(ZipError::BadLocalHeader)?;
    within(name_at, name_len as u32).ok_or(ZipError::BadLocalHeader)?;
    read_exact_at(reader, name_at, name)?;
    if !is_name(name) {
        return Err(ZipError::BadLocalHeader);
    }
    let payload = (name_at + name_len as u32)
        .checked_add(extra_len)
        .ok_or(ZipError::BadLocalHeader)?;
    within(payload, entry.compressed_size).ok_or(ZipError::BadLocalHeader)?;
    Ok(payload)
}

/// Fills `out` from `offset`; a short read is [`ZipError::Io`].
pub fn read_payload_at<R: ReadAt>(
    reader: &mut R,
    offset: u32,
    out: &mut [u8],
) -> Result<(), ZipError> {
    read_exact_at(reader, offset, out)
}

/// Fills a buffer with compressed bytes from an offset into an entry's data.
pub type FetchAt<'a> = dyn FnMut(u32, &mut [u8]) -> Result<(), ZipError> + 'a;

/// Inflates a deflated entry's `compressed_size` bytes of data and hands
/// `emit` the output in pieces of at most `emit_limit` bytes, as
/// [`ZipStream::read_entry_to_sink`] does. `fetch` fills a buffer with the
/// compressed bytes from an offset into the data (for an entry found by
/// [`entry_payload_at`], a read of the archive at the payload plus that
/// offset), a piece of `input` at a time. Either closure stops the inflate
/// by returning an error, which comes back unchanged: `fetch` gives a
/// caller a say between pieces even where the output never fills.
pub fn inflate_to_sink(
    fetch: &mut FetchAt<'_>,
    compressed_size: u32,
    input: &mut [u8],
    emit_limit: usize,
    inflate_scratch: &mut ZipInflateScratch,
    emit: &mut dyn FnMut(&[u8]) -> Result<(), ZipError>,
) -> Result<(), ZipError> {
    inflate_chunks_to_sink(
        fetch,
        compressed_size,
        input,
        emit_limit,
        inflate_scratch,
        emit,
    )
    .map(|_| ())
}

/// What [`build_central_index`] made of the directory.
struct CentralIndex<'a> {
    records: &'a [u8],
    /// Every entry fit.
    complete: bool,
    /// An indexed entry's name looks like an image.
    images: bool,
}

/// One sequential pass over a central directory too large for the tail
/// scratch, emitting bounded `(name hash, entry)` records into `scratch`.
/// Returns the encoded records, whether every entry fit, and whether any
/// indexed name looks like an image. Sequential reads are the access
/// pattern storage likes; afterwards each lookup is a RAM scan plus one
/// local-header verification read, instead of a per-lookup walk of the
/// whole directory on storage.
fn build_central_index<'a, R>(
    reader: &mut R,
    central_offset: u32,
    entry_count: u16,
    scratch: &'a mut [u8],
) -> Result<CentralIndex<'a>, ZipError>
where
    R: ReadAt,
{
    let capacity = scratch.len() / CENTRAL_INDEX_RECORD_BYTES;
    let indexed = (entry_count as usize).min(capacity);
    let mut cursor = central_offset;
    let mut header = [0u8; 46];
    let mut name_chunk = [0u8; 64];
    let mut images = false;
    for slot in 0..indexed {
        read_exact_at(reader, cursor, &mut header)?;
        if read_u32(&header, 0)? != 0x0201_4b50 {
            return Err(ZipError::BadCentralDirectory);
        }
        let compression_method = read_u16(&header, 10)?;
        let compressed_size = read_u32(&header, 20)?;
        let uncompressed_size = read_u32(&header, 24)?;
        let name_len = read_u16(&header, 28)? as u32;
        let extra_len = read_u16(&header, 30)? as u32;
        let comment_len = read_u16(&header, 32)? as u32;
        let local_header_offset = read_u32(&header, 42)?;

        let mut hash = FNV_OFFSET;
        let mut name_cursor = cursor
            .checked_add(46)
            .ok_or(ZipError::BadCentralDirectory)?;
        let mut remaining = name_len;
        // The first read takes what is left over past whole chunks, so the
        // last holds the name's end, where an image's extension is.
        let mut take = match name_len as usize % name_chunk.len() {
            0 => name_chunk.len(),
            rest => rest,
        };
        let mut last = 0;
        let mut utf8 = Utf8Pieces::new();
        while remaining > 0 {
            take = take.min(remaining as usize);
            read_exact_at(reader, name_cursor, &mut name_chunk[..take])?;
            hash = fnv1a_update(hash, &name_chunk[..take]);
            utf8.push(&name_chunk[..take]);
            name_cursor = name_cursor
                .checked_add(take as u32)
                .ok_or(ZipError::BadCentralDirectory)?;
            remaining -= take as u32;
            last = take;
            take = name_chunk.len();
        }
        // A tail of a longer name still holds the extension and the byte
        // before its dot, which is all the check looks at. A name that is
        // not UTF-8 is passed over, as a walk passes it over: nothing could
        // look it up.
        images |= utf8.whole() && crate::image::index::is_image_name(&name_chunk[..last]);

        let record = &mut scratch
            [slot * CENTRAL_INDEX_RECORD_BYTES..(slot + 1) * CENTRAL_INDEX_RECORD_BYTES];
        record[0..4].copy_from_slice(&hash.to_le_bytes());
        record[4..8].copy_from_slice(&local_header_offset.to_le_bytes());
        record[8..12].copy_from_slice(&compressed_size.to_le_bytes());
        record[12..16].copy_from_slice(&uncompressed_size.to_le_bytes());
        record[16..18].copy_from_slice(&compression_method.to_le_bytes());
        record[18..20].copy_from_slice(&[0u8; 2]);

        cursor = cursor
            .checked_add(46)
            .and_then(|value| value.checked_add(name_len))
            .and_then(|value| value.checked_add(extra_len))
            .and_then(|value| value.checked_add(comment_len))
            .ok_or(ZipError::BadCentralDirectory)?;
    }
    Ok(CentralIndex {
        records: &scratch[..indexed * CENTRAL_INDEX_RECORD_BYTES],
        complete: indexed == entry_count as usize,
        images,
    })
}

/// Checks that a name read in pieces is UTF-8, though a character may
/// straddle two pieces: a piece's unfinished last character is held over
/// and finished with the next piece's first bytes.
struct Utf8Pieces {
    held: [u8; 4],
    held_len: usize,
    valid: bool,
}

impl Utf8Pieces {
    fn new() -> Self {
        Self {
            held: [0; 4],
            held_len: 0,
            valid: true,
        }
    }

    fn push(&mut self, mut piece: &[u8]) {
        if !self.valid {
            return;
        }
        if self.held_len > 0 {
            // The held bytes start a character that from_utf8 found
            // unfinished, so its first byte gives its length.
            let width = match self.held[0] {
                0xC0..=0xDF => 2,
                0xE0..=0xEF => 3,
                _ => 4,
            };
            let take = (width - self.held_len).min(piece.len());
            self.held[self.held_len..self.held_len + take].copy_from_slice(&piece[..take]);
            self.held_len += take;
            piece = &piece[take..];
            if self.held_len < width {
                return;
            }
            self.valid = core::str::from_utf8(&self.held[..width]).is_ok();
            self.held_len = 0;
            if !self.valid {
                return;
            }
        }
        match core::str::from_utf8(piece) {
            Ok(_) => {}
            Err(error) if error.error_len().is_none() => {
                let rest = &piece[error.valid_up_to()..];
                self.held[..rest.len()].copy_from_slice(rest);
                self.held_len = rest.len();
            }
            Err(_) => self.valid = false,
        }
    }

    /// The pieces so far make a whole UTF-8 string.
    fn whole(&self) -> bool {
        self.valid && self.held_len == 0
    }
}

const CENTRAL_HEADER_BYTES: usize = 46;

/// A central-directory entry's fixed 46-byte header.
struct CentralHeader {
    method: u16,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
    name_len: usize,
    /// Extra field and comment, which follow the name.
    trailer_len: u32,
}

impl CentralHeader {
    fn parse(bytes: &[u8]) -> Result<Self, ZipError> {
        if read_u32(bytes, 0)? != 0x0201_4b50 {
            return Err(ZipError::BadCentralDirectory);
        }
        Ok(Self {
            method: read_u16(bytes, 10)?,
            compressed_size: read_u32(bytes, 20)?,
            uncompressed_size: read_u32(bytes, 24)?,
            name_len: usize::from(read_u16(bytes, 28)?),
            trailer_len: u32::from(read_u16(bytes, 30)?) + u32::from(read_u16(bytes, 32)?),
            local_header_offset: read_u32(bytes, 42)?,
        })
    }

    fn entry<'n>(&self, name: &'n str) -> ZipEntry<'n> {
        ZipEntry {
            name,
            compression_method: self.method,
            compressed_size: self.compressed_size,
            uncompressed_size: self.uncompressed_size,
            local_header_offset: self.local_header_offset,
        }
    }

    /// Where the next entry starts, for this one at `at`.
    fn next(&self, at: u32) -> Result<u32, ZipError> {
        at.checked_add(CENTRAL_HEADER_BYTES as u32 + self.name_len as u32)
            .and_then(|end| end.checked_add(self.trailer_len))
            .ok_or(ZipError::BadCentralDirectory)
    }
}

/// The stretch of the archive a walk's buffer holds: `held` bytes from
/// offset `at`.
struct CentralWindow {
    at: u32,
    held: usize,
}

impl CentralWindow {
    /// Makes the buffer hold `len` bytes from `offset`, reading a buffer's
    /// worth from there when it does not already. False when `len` is more
    /// than the buffer holds.
    fn cover<R: ReadAt>(
        &mut self,
        reader: &mut R,
        buf: &mut [u8],
        end: u32,
        offset: u32,
        len: usize,
    ) -> Result<bool, ZipError> {
        if len > buf.len() {
            return Ok(false);
        }
        let start = offset.wrapping_sub(self.at) as usize;
        if offset >= self.at && start + len <= self.held {
            return Ok(true);
        }
        let available = end
            .checked_sub(offset)
            .ok_or(ZipError::BadCentralDirectory)? as usize;
        if available < len {
            return Err(ZipError::BadCentralDirectory);
        }
        let take = buf.len().min(available);
        self.held = 0;
        read_exact_at(reader, offset, &mut buf[..take])?;
        (self.at, self.held) = (offset, take);
        Ok(true)
    }

    /// The held bytes from `offset`, which [`CentralWindow::cover`] made
    /// sure of.
    fn bytes<'b>(&self, buf: &'b [u8], offset: u32) -> &'b [u8] {
        let start = offset.wrapping_sub(self.at) as usize;
        buf.get(start..self.held).unwrap_or(&[])
    }
}

fn find_entry_in_central_cache(
    central: &[u8],
    entry_count: u16,
    name: &str,
) -> Result<OwnedZipEntry, ZipError> {
    let mut cursor = 0usize;
    for _ in 0..entry_count {
        if read_u32(central, cursor)? != 0x0201_4b50 {
            return Err(ZipError::BadCentralDirectory);
        }
        let compression_method = read_u16(central, cursor + 10)?;
        let compressed_size = read_u32(central, cursor + 20)?;
        let uncompressed_size = read_u32(central, cursor + 24)?;
        let name_len = read_u16(central, cursor + 28)? as usize;
        let extra_len = read_u16(central, cursor + 30)? as usize;
        let comment_len = read_u16(central, cursor + 32)? as usize;
        let local_header_offset = read_u32(central, cursor + 42)?;

        let name_start = cursor
            .checked_add(46)
            .ok_or(ZipError::BadCentralDirectory)?;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or(ZipError::BadCentralDirectory)?;
        let entry_name = central
            .get(name_start..name_end)
            .ok_or(ZipError::BadCentralDirectory)?;
        if entry_name == name.as_bytes() {
            return Ok(OwnedZipEntry {
                compression_method,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }

        cursor = name_end
            .checked_add(extra_len)
            .and_then(|value| value.checked_add(comment_len))
            .ok_or(ZipError::BadCentralDirectory)?;
    }
    Err(ZipError::EntryNotFound)
}

pub struct ZipArchive<'a> {
    bytes: &'a [u8],
    central_offset: usize,
    entry_count: usize,
}

impl<'a> ZipArchive<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, ZipError> {
        let eocd = find_eocd(bytes).ok_or(ZipError::MissingEndOfCentralDirectory)?;
        if eocd + 22 > bytes.len() {
            return Err(ZipError::BadCentralDirectory);
        }
        let entry_count = read_u16(bytes, eocd + 10)? as usize;
        let central_size = read_u32(bytes, eocd + 12)? as usize;
        let central_offset = read_u32(bytes, eocd + 16)? as usize;
        if central_offset
            .checked_add(central_size)
            .filter(|end| *end <= bytes.len())
            .is_none()
        {
            return Err(ZipError::BadCentralDirectory);
        }
        Ok(Self {
            bytes,
            central_offset,
            entry_count,
        })
    }

    pub fn entries(&self) -> ZipEntries<'a> {
        ZipEntries {
            bytes: self.bytes,
            cursor: self.central_offset,
            remaining: self.entry_count,
        }
    }

    pub fn find(&self, name: &str) -> Result<ZipEntry<'a>, ZipError> {
        self.entries()
            .find(|entry| entry.map(|entry| entry.name == name).unwrap_or(false))
            .ok_or(ZipError::EntryNotFound)?
    }

    pub fn read_entry(&self, entry: ZipEntry<'a>, output: &mut [u8]) -> Result<usize, ZipError> {
        let compressed = self.entry_payload(entry)?;
        match entry.compression_method {
            0 => {
                if entry.compressed_size != entry.uncompressed_size {
                    return Err(ZipError::BadLocalHeader);
                }
                if output.len() < compressed.len() {
                    return Err(ZipError::OutputTooSmall);
                }
                output[..compressed.len()].copy_from_slice(compressed);
                Ok(compressed.len())
            }
            8 => decompress_slice_iter_to_slice(output, core::iter::once(compressed), false, true)
                .map_err(|_| ZipError::Inflate),
            _ => Err(ZipError::UnsupportedCompression),
        }
    }

    fn entry_payload(&self, entry: ZipEntry<'a>) -> Result<&'a [u8], ZipError> {
        let offset = entry.local_header_offset as usize;
        if read_u32(self.bytes, offset)? != 0x0403_4b50 {
            return Err(ZipError::BadLocalHeader);
        }
        let name_len = read_u16(self.bytes, offset + 26)? as usize;
        let extra_len = read_u16(self.bytes, offset + 28)? as usize;
        let start = offset
            .checked_add(30)
            .and_then(|value| value.checked_add(name_len))
            .and_then(|value| value.checked_add(extra_len))
            .ok_or(ZipError::BadLocalHeader)?;
        let end = start
            .checked_add(entry.compressed_size as usize)
            .ok_or(ZipError::BadLocalHeader)?;
        self.bytes.get(start..end).ok_or(ZipError::BadLocalHeader)
    }
}

pub struct ZipEntries<'a> {
    bytes: &'a [u8],
    cursor: usize,
    remaining: usize,
}

impl<'a> Iterator for ZipEntries<'a> {
    type Item = Result<ZipEntry<'a>, ZipError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let result = parse_central_entry(self.bytes, self.cursor);
        if let Ok((entry, next_cursor)) = result {
            self.cursor = next_cursor;
            Some(Ok(entry))
        } else {
            self.remaining = 0;
            Some(result.map(|(entry, _)| entry))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpubError {
    Zip(ZipError),
    Utf8,
    MissingContainer,
    MissingOpfPath,
    MissingOpf,
    TooManySpineItems,
    /// The idle metadata probe exceeded its decompressed OPF budget.
    MetadataTooLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XhtmlError {
    TooManyRuns,
    NestingTooDeep,
    /// The chapter links stylesheets its rule table does not hold. Nothing
    /// has been pushed: load them and parse the chapter again.
    StylesheetsWanted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TocError {
    TooManyItems,
    NestingTooDeep,
}

/// The image's own text run, even when no text has reached the sink yet.
/// Indentation is emitted only if the image or its fallback is visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageContext {
    pub leading_spaces: u16,
    pub mode: TextMode,
    pub(crate) resolved: Option<crate::image::paragraph::Lookup>,
    pub role: TextRole,
    pub style: FontStyle,
    pub align: TextAlign,
}

pub(crate) fn emit_pre_leading_spaces<S: XhtmlBlockSink + ?Sized>(
    sink: &mut S,
    mut count: u16,
    role: TextRole,
    style: FontStyle,
    align: TextAlign,
    offset: u32,
) -> Result<u32, XhtmlError> {
    const CHUNK_CHARS: usize = 32;
    const CHUNK: &str = "\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}";
    let mut taken = 0u32;
    while count > 0 {
        let take = usize::from(count).min(CHUNK_CHARS);
        let text = &CHUNK[..take * 2];
        sink.push_text_run(
            text,
            role,
            style,
            align,
            false,
            TextMode::Preformatted,
            offset.saturating_add(taken),
        )?;
        taken = taken.saturating_add(crate::anchor::block_stream_len(text.len()));
        count -= take as u16;
    }
    Ok(taken)
}

pub trait XhtmlBlockSink {
    /// Take one block of a spine item's content.
    ///
    /// `logical_offset` is where this block starts in that item's logical
    /// content stream, the coordinate space `proto::anchor` defines. It is
    /// assigned here because this is the only place that sees blocks before
    /// anything wraps them: a sink that lays text out into lines cannot
    /// recover it afterwards, since its own offsets move with the font.
    fn push_block(
        &mut self,
        text: &str,
        role: TextRole,
        style: FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        logical_offset: u32,
    ) -> Result<(), XhtmlError>;

    /// A text run with its paragraph's layout mode. Sinks that neither
    /// indent nor rewrite prose can consume it as an ordinary block.
    #[expect(clippy::too_many_arguments)] // Sink trait method carrying one text run's style and anchor offset.
    fn push_text_run(
        &mut self,
        text: &str,
        role: TextRole,
        style: FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        _mode: TextMode,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        self.push_block(text, role, style, align, paragraph_end, logical_offset)
    }

    /// An `<img>` in the chapter. The parser has already ended the open
    /// paragraph, unless the sink [`XhtmlBlockSink::wants_inline_images`]:
    /// then it has ended only the open run (pushed as a block that does not
    /// end its paragraph, a lone space included), and the image belongs to
    /// the paragraph, between that run and the next.
    ///
    /// Both values are raw attribute slices borrowed from the parser's
    /// input, entities and percent-escapes intact: `src` is empty when the
    /// tag has none, and `alt` is `None` when the tag has no `alt`. Resolve
    /// `src` with [`crate::image::path::resolve_image_path`]; nothing is
    /// copied here, because this runs at the deepest point of a book build.
    ///
    /// `logical_offset` is where the image sits in the item's logical
    /// content stream, and the sink answers with how much of the stream the
    /// image takes: what it pushed for it, by the rule in `proto::anchor`
    /// (a block's text and one byte, or one byte for an image shown as
    /// itself). The default pushes the alt-text placeholder the reader has
    /// always shown, through [`push_image_placeholder`], and takes its
    /// length.
    fn push_image(
        &mut self,
        src: &str,
        alt: Option<&str>,
        logical_offset: u32,
    ) -> Result<u32, XhtmlError> {
        let _ = src;
        push_image_placeholder(self, alt, logical_offset)
    }

    /// An `<img>` in a block whose start tag floats it left (class
    /// `figleft`, or a `float: left` style), for a sink that
    /// [`XhtmlBlockSink::wants_inline_images`]: Project Gutenberg's markup
    /// for a drop cap set beside the paragraph it starts. Otherwise as
    /// [`XhtmlBlockSink::push_image`], which the default calls.
    fn push_floated_image(
        &mut self,
        src: &str,
        alt: Option<&str>,
        logical_offset: u32,
    ) -> Result<u32, XhtmlError> {
        self.push_image(src, alt, logical_offset)
    }

    /// Whether an `<img>` stays in its paragraph. The default, false, ends
    /// the paragraph before every image, as the parser always did, so a
    /// sink that does not lay images out inside lines sees no change.
    fn wants_inline_images(&self) -> bool {
        false
    }

    /// Whether an `<img>` placed visible content (`push_image_with_break` is
    /// preferred when callers need visibility together with scene breaks).
    fn last_image_visible(&self) -> bool {
        true
    }

    /// Whether a non-inline `<img>` (when [`Self::wants_inline_images`] is
    /// false) will place visible content. The default matches
    /// [`push_image_placeholder_with_break`], allowing the parser to leave an
    /// open preformatted line intact across an invisible placeholder
    /// (`alt=""`, whitespace-only, or dropped formatting marks). Sinks with
    /// `wants_inline_images() == false` that override `push_image_with_break`
    /// to display images regardless of `alt` should override this too.
    fn non_inline_image_visible(&self, src: &str, alt: Option<&str>) -> bool {
        let _ = src;
        image_placeholder_visible(alt, false)
    }

    /// Before committing a possible decorative separator, an image-aware
    /// sink may consume an invisible image and return its logical length.
    /// Otherwise the context carries its lookup through the intervening text.
    fn prepare_after_stars(
        &mut self,
        _src: &str,
        _alt: Option<&str>,
        _context: &mut ImageContext,
    ) -> Result<Option<u32>, XhtmlError> {
        Ok(None)
    }

    /// Like [`XhtmlBlockSink::push_image`], returning `(bytes_taken, visible)`
    /// and emitting `* * *` when `scene_break_before` and `visible` are true.
    /// Any deferred preformatted spaces in `context` are
    /// emitted right after any scene break and only when the image is visible.
    ///
    /// The default delegates to [`push_image_placeholder_with_break`], so any
    /// placeholder sink avoids emitting orphan scene breaks for invisible
    /// placeholders (`alt=""`, whitespace-only, or dropped formatting marks).
    /// Sinks that resolve images (`ImageParagraphSink`) or override
    /// [`XhtmlBlockSink::push_image`] must override this method too.
    fn push_image_with_break(
        &mut self,
        src: &str,
        alt: Option<&str>,
        floated: bool,
        logical_offset: u32,
        scene_break_before: bool,
        context: Option<ImageContext>,
    ) -> Result<(u32, bool), XhtmlError> {
        let _ = (src, floated);
        push_image_placeholder_with_break(self, alt, logical_offset, scene_break_before, context)
    }

    /// The `<image>` inside an `<svg>` wrapper, for a sink whose
    /// [`XhtmlBlockSink::wants_svg_images`] says so. The parser has already
    /// ended the open paragraph. `href` is the raw `href` or `xlink:href`,
    /// as `src` is for [`XhtmlBlockSink::push_image`]; an svg image has no
    /// alt. When `scene_break_before` is true, a visible image consumes and
    /// emits that break before itself; a hidden/missing image returns `Ok(0)`
    /// without consuming it. Answers as `push_image` does. The default pushes
    /// nothing and takes nothing: an svg image never had a placeholder, so one
    /// that cannot be shown leaves no trace.
    fn push_svg_image(
        &mut self,
        href: &str,
        logical_offset: u32,
        scene_break_before: bool,
    ) -> Result<u32, XhtmlError> {
        let _ = (href, logical_offset, scene_break_before);
        Ok(0)
    }

    /// Whether the first `<image>` with an `href` or `xlink:href` inside
    /// each `<svg>` (the markup most covers use) reaches
    /// [`XhtmlBlockSink::push_svg_image`]. The rest of the svg is skipped
    /// either way. The default, false, keeps svg subtrees skipped whole with
    /// no calls at all, as before images had hooks, so the paragraph around
    /// an svg is not ended early either.
    fn wants_svg_images(&self) -> bool {
        false
    }

    /// An image resolved against the book's image index, shown alone as a
    /// block: its own centred paragraph. Only the image-aware sink
    /// (`proto::image::paragraph`) and the content-stream replay call this,
    /// never the parser. `alt` is the raw attribute, cut to the content
    /// token's bound. The image takes one byte of the stream. The default
    /// pushes the cleaned alt as the placeholder the reader always saw.
    fn push_image_block(
        &mut self,
        image: crate::image::token::ContentImage,
        alt: &str,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        let _ = image;
        let mut text = [0u8; crate::image::token::IMAGE_ALT_MAX_BYTES];
        let len = image_alt_text(Some(alt), &mut text);
        let text = core::str::from_utf8(&text[..len]).unwrap_or("");
        self.push_block(
            text,
            TextRole::Body,
            FontStyle::Italic,
            TextAlign::Center,
            true,
            logical_offset,
        )
    }

    /// An image resolved against the book's image index, inside its
    /// paragraph: placed in the line as a word is, after a space when
    /// `leading_space`, at the paragraph's role, style and alignment. A
    /// `drop_cap` opens its paragraph's first line in the indent's place.
    /// Called as [`XhtmlBlockSink::push_image_block`] is. The image takes
    /// one byte of the stream. The default drops it: a sink that does not
    /// lay images out inside lines has nothing to put there.
    #[expect(clippy::too_many_arguments)] // Sink trait method carrying one inline image token and surrounding run state.
    fn push_inline_image(
        &mut self,
        image: crate::image::token::ContentImage,
        leading_space: bool,
        drop_cap: bool,
        mode: TextMode,
        role: TextRole,
        style: FontStyle,
        align: TextAlign,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        let _ = (
            image,
            leading_space,
            drop_cap,
            mode,
            role,
            style,
            align,
            logical_offset,
        );
        Ok(())
    }
}

/// The placeholder an image has always become: its raw `alt`, or `[Image]`
/// when it has none, as one italic centred paragraph, at `logical_offset`.
/// Returns the stream bytes it took: the text and one, as for any block.
/// An empty `alt` pushes an empty paragraph, which sinks drop.
///
/// The default [`XhtmlBlockSink::push_image`]; a sink that shows images
/// calls [`image_alt_text`] for the ones it cannot show instead, which
/// cleans the text.
// Kept out of line so it stays off the parser's own frame, which every
// block of every chapter passes through.
#[inline(never)]
pub fn push_image_placeholder<S: XhtmlBlockSink + ?Sized>(
    sink: &mut S,
    alt: Option<&str>,
    logical_offset: u32,
) -> Result<u32, XhtmlError> {
    let text = alt.unwrap_or("[Image]");
    sink.push_block(
        text,
        TextRole::Body,
        FontStyle::Italic,
        TextAlign::Center,
        true,
        logical_offset,
    )?;
    Ok(crate::anchor::block_stream_len(text.len()))
}

fn image_placeholder_visible(alt: Option<&str>, preformatted: bool) -> bool {
    let text = alt.unwrap_or("[Image]");
    text.chars().any(|ch| {
        if ch == '\u{3000}' {
            preformatted
        } else {
            !ch.is_ascii_whitespace()
                && ch != '\u{00AD}'
                && !crate::text::is_dropped_layout_char(ch)
        }
    })
}

/// [`push_image_placeholder`] that settles `scene_break_before` and any
/// deferred leading spaces only when the placeholder text carries
/// visible layout content.
#[inline(never)]
pub fn push_image_placeholder_with_break<S: XhtmlBlockSink + ?Sized>(
    sink: &mut S,
    alt: Option<&str>,
    logical_offset: u32,
    scene_break_before: bool,
    context: Option<ImageContext>,
) -> Result<(u32, bool), XhtmlError> {
    let preformatted = context.is_some_and(|ctx| ctx.mode == TextMode::Preformatted);
    let visible = image_placeholder_visible(alt, preformatted);
    let mut offset = logical_offset;
    let mut prefix_taken = 0u32;
    if visible {
        if scene_break_before {
            sink.push_block(
                "* * *",
                TextRole::Body,
                FontStyle::Regular,
                TextAlign::Center,
                true,
                offset,
            )?;
            let break_taken = crate::anchor::block_stream_len("* * *".len());
            prefix_taken = prefix_taken.saturating_add(break_taken);
            offset = offset.saturating_add(break_taken);
        }
        if let Some(pre) = context.filter(|pre| pre.leading_spaces > 0) {
            let pre_taken = emit_pre_leading_spaces(
                sink,
                pre.leading_spaces,
                pre.role,
                pre.style,
                pre.align,
                offset,
            )?;
            prefix_taken = prefix_taken.saturating_add(pre_taken);
            offset = offset.saturating_add(pre_taken);
        }
    }
    let taken = push_image_placeholder(sink, alt, offset)?;
    Ok((prefix_taken.saturating_add(taken), visible))
}

/// The text the placeholder of an image that cannot be shown carries when
/// the book has an image index: its `alt` with entities decoded and HTML
/// whitespace collapsed, or `[Image]` when it has none, written into `out`
/// and cut on a character boundary where `out` ends. Returns its length. A
/// sink that holds an image back before deciding where it goes keeps this
/// instead of the borrowed attribute.
pub fn image_alt_text(alt: Option<&str>, out: &mut [u8]) -> usize {
    let text = alt.unwrap_or("[Image]");
    let mut len = 0usize;
    let mut previous_space = false;
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let (ch, advance) = if let Some(decoded) = decode_html_entity(rest) {
            (decoded, rest.find(';').map(|index| index + 1).unwrap_or(1))
        } else {
            let Some(ch) = rest.chars().next() else {
                break;
            };
            (ch, ch.len_utf8())
        };
        let ch = if is_html_space(ch) {
            if previous_space {
                cursor += advance;
                continue;
            }
            ' '
        } else {
            ch
        };
        let Some(room) = out.get_mut(len..len + ch.len_utf8()) else {
            break;
        };
        len += ch.encode_utf8(room).len();
        previous_space = ch == ' ';
        cursor += advance;
    }
    len
}

/// Whether an image's `alt` (the raw attribute) names a single letter,
/// optionally after an opening quote: how Project Gutenberg labels a drop
/// cap set as an image (`alt="T"`, `alt="&quot;C"`).
pub fn alt_is_initial(alt: &str) -> bool {
    let mut out = [0u8; 16];
    let len = image_alt_text(Some(alt), &mut out);
    let text = core::str::from_utf8(&out[..len]).unwrap_or("").trim();
    let mut chars = text.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(letter), None, None) => letter.is_alphabetic(),
        (Some(quote), Some(letter), None) => {
            !quote.is_alphanumeric() && !quote.is_whitespace() && letter.is_alphabetic()
        }
        _ => false,
    }
}

pub trait EpubTocSink {
    fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError>;
}

mod css;

pub use css::{
    CssRules, CssStyle, CssTableState, CSS_RULE_BYTES, CSS_WORK_BYTES, MAX_STYLESHEET_BYTES,
    MAX_STYLESHEET_LINKS,
};

impl From<ZipError> for EpubError {
    fn from(value: ZipError) -> Self {
        Self::Zip(value)
    }
}

/// A byte range inside the OPF text, resolved on demand. Spine and manifest
/// items hold spans instead of `&str` so they carry no lifetime and pack into
/// half the space -- letting the (transient, build-time) spine and manifest
/// tables hold a long book's chapters within the tight EPUB-open stack budget,
/// where fat `&str` items (8 bytes each on 32-bit) overflowed it. This mirrors
/// the offset+len encoding every stored record already uses (`TocRecord`,
/// `BlockRecord`, `SpineRecord`). The OPF is <= 16 KB, so `u16` always fits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Span {
    pub off: u16,
    pub len: u16,
}

impl Span {
    /// The slice of `opf` this span indexes. Empty if the span is out of range
    /// (it never is for spans built from `opf` itself).
    pub fn of<'a>(&self, opf: &'a str) -> &'a str {
        let start = self.off as usize;
        opf.get(start..start + self.len as usize).unwrap_or("")
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SpineItem {
    pub href: Span,
    pub media_type: Span,
    pub properties: Span,
}

pub struct EpubPackage<'a> {
    pub meta: BookMeta<'a>,
    /// The OPF text the spine/manifest spans index into; resolve with `Span::of`.
    pub opf_text: &'a str,
    pub opf_path: &'a str,
    pub text_reference_href: Option<&'a str>,
    /// The package's first `dc:language` tag (`en`, `en-GB`, `sv`, ...).
    pub language: Option<&'a str>,
    /// The guide's `cover` page reference: an XHTML page that only frames
    /// the cover image (not the image itself, which is `cover_href`).
    pub cover_page_href: Option<&'a str>,
    pub nav_href: Option<&'a str>,
    pub ncx_href: Option<&'a str>,
    /// The cover image's href: the `cover-image` item, else an image whose id
    /// or href says cover.
    pub cover_href: Option<&'a str>,
    /// True when the OPF held more spine items than `MAX_SPINE_ITEMS`, so the
    /// spine (and the book) is clipped. Callers flag the book partial instead
    /// of silently dropping the tail chapters.
    pub spine_truncated: bool,
    pub spine: Spine<'a>,
}

/// The package's spine, in reading order, as stored in the OPF arena: one
/// `SPINE_SLOT_BYTES` slot per item at the arena's top (item 0 highest), each
/// holding the item's href span and its interned media type and properties.
#[derive(Clone, Copy)]
pub struct Spine<'a> {
    /// The arena up to its top; slot `i` ends `i * SPINE_SLOT_BYTES` below.
    arena: &'a [u8],
    len: usize,
    interned: [Span; OPF_INTERNED_VALUES],
}

impl<'a> Spine<'a> {
    const fn empty() -> Self {
        Self {
            arena: &[],
            len: 0,
            interned: [Span { off: 0, len: 0 }; OPF_INTERNED_VALUES],
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<SpineItem> {
        if index >= self.len {
            return None;
        }
        let slot = SpineSlot::read(self.arena, index);
        let interned = |value: u8| {
            self.interned
                .get(value as usize)
                .copied()
                .unwrap_or_default()
        };
        Some(SpineItem {
            href: slot.href,
            media_type: interned(slot.media_type),
            properties: interned(slot.properties),
        })
    }

    pub fn first(&self) -> Option<SpineItem> {
        self.get(0)
    }

    pub fn iter(&self) -> impl Iterator<Item = SpineItem> + Clone + 'a {
        let spine = *self;
        (0..spine.len).filter_map(move |index| spine.get(index))
    }
}

impl<'a> EpubPackage<'a> {
    /// The href of a spine item, resolved against this package's OPF text.
    pub fn spine_href(&self, item: &SpineItem) -> &'a str {
        item.href.of(self.opf_text)
    }

    pub fn chapters(&self, output: &mut Vec<ChapterMeta<'a>, MAX_SPINE_ITEMS>) {
        output.clear();
        for (index, spine) in self.spine.iter().enumerate() {
            let href = spine.href.of(self.opf_text);
            let title = href.rsplit('/').next().unwrap_or(href);
            let _ = output.push(ChapterMeta {
                title,
                spine_index: index as u16,
                source_href: href,
            });
        }
    }
}

pub fn load_epub_package<'a>(
    epub_bytes: &'a [u8],
    container_scratch: &'a mut [u8],
    opf_scratch: &'a mut [u8],
    opf_arena: &'a mut [u8],
    book_id: BookId,
    source_path: &'a str,
) -> Result<EpubPackage<'a>, EpubError> {
    let zip = ZipArchive::new(epub_bytes)?;
    let container = zip.find("META-INF/container.xml")?;
    let container_len = zip.read_entry(container, container_scratch)?;
    let container_xml =
        core::str::from_utf8(&container_scratch[..container_len]).map_err(|_| EpubError::Utf8)?;
    let opf_path =
        find_attr_value(container_xml, "rootfile", "full-path").ok_or(EpubError::MissingOpfPath)?;

    let opf_entry = zip.find(opf_path).map_err(|_| EpubError::MissingOpf)?;
    let opf_len = zip.read_entry(opf_entry, opf_scratch)?;
    parse_opf(
        &opf_scratch[..opf_len],
        opf_arena,
        book_id,
        source_path,
        epub_bytes.len() as u32,
        opf_path,
    )
}

/// Helper to extract the OPF path from an EPUB's META-INF/container.xml entry
/// using the streaming Zip operations. Errors keep their nature — zip
/// failures stay `EpubError::Zip`, text and structure failures map to
/// `Utf8`/`MissingOpfPath` — matching `load_epub_package`'s handling of
/// the identical cases so callers surface the right diagnostics.
pub fn load_container_xml_and_find_opf_path<Z: EpubZipOps>(
    zip: &mut Z,
    header_scratch: &mut [u8; 46],
    name_scratch: &mut [u8],
    compressed_scratch: &mut [u8],
    container_scratch: &mut [u8],
    zip_inflate: &mut ZipInflateScratch,
    opf_path_buf: &mut heapless::String<256>,
) -> Result<(), EpubError> {
    let container_entry = zip
        .find_entry("META-INF/container.xml", header_scratch, name_scratch)
        .map_err(EpubError::Zip)?;
    let container_len = zip
        .read_entry_streamed(
            container_entry,
            compressed_scratch,
            container_scratch,
            zip_inflate,
        )
        .map_err(EpubError::Zip)?;
    let container_xml =
        core::str::from_utf8(&container_scratch[..container_len]).map_err(|_| EpubError::Utf8)?;
    let opf_path =
        find_attr_value(container_xml, "rootfile", "full-path").ok_or(EpubError::MissingOpfPath)?;
    opf_path_buf.clear();
    opf_path_buf
        .push_str(opf_path)
        .map_err(|_| EpubError::Zip(ZipError::NameTooLong))?;
    Ok(())
}

/// Metadata retained by an idle OPF probe, independent of the reading
/// package. Every field has a fixed RAM and catalog budget.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LibraryMetadata {
    pub title: Option<heapless::String<64>>,
    pub title_suffix: heapless::String<{ crate::catalog::CATALOG_TITLE_SUFFIX_BYTES }>,
    /// Normalized title length, saturated at 255; zero means unavailable.
    /// Retained so presentation can distinguish physical overlap from
    /// coincidentally matching prefix and suffix text.
    pub title_len: u8,
    pub series: heapless::String<{ crate::catalog::CATALOG_SERIES_BYTES }>,
    pub volume: heapless::String<{ crate::catalog::CATALOG_VOLUME_BYTES }>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LibraryCapture {
    #[default]
    None,
    Title,
    Collection,
    CollectionType,
    Position,
}

// Keep collection identities separate: an EPUB may declare a set and a series,
// and either collection's refinements can appear before or after its name.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LibraryCollectionKind {
    #[default]
    Unknown,
    Series,
    Other,
}

#[derive(Default)]
struct LibraryCollection {
    id: heapless::String<64>,
    name: heapless::String<{ crate::catalog::CATALOG_SERIES_BYTES }>,
    name_truncated: bool,
    kind: LibraryCollectionKind,
    position: heapless::String<{ crate::catalog::CATALOG_VOLUME_BYTES }>,
}

// A bounded number of distinct collections/refinement targets, without
// confusing different ids or allocating on the heap.
fn library_collection_slot<'a>(
    collections: &'a mut heapless::Vec<LibraryCollection, 8>,
    id: &str,
) -> Option<&'a mut LibraryCollection> {
    if id.is_empty() {
        return None;
    }
    if let Some(index) = collections.iter().position(|entry| entry.id.as_str() == id) {
        return collections.get_mut(index);
    }
    let mut collection = LibraryCollection::default();
    collection.id.push_str(id).ok()?;
    collections.push(collection).ok()?;
    collections.last_mut()
}

/// Stream a whole title without holding it: the first 64 bytes continue to
/// serve title sorting, while a rolling suffix retains trailing volume markers.
#[derive(Default)]
struct LibraryMetadataCollector {
    result: LibraryMetadata,
    in_metadata: bool,
    capture: LibraryCapture,
    capture_text: heapless::String<128>,
    capture_refines: heapless::String<64>,
    capture_id: heapless::String<64>,
    title_done: bool,
    title_overflow: bool,
    title_space: bool,
    title_len: u8,
    collections: heapless::Vec<LibraryCollection, 8>,
    calibre_series: heapless::String<{ crate::catalog::CATALOG_SERIES_BYTES }>,
    calibre_series_truncated: bool,
    calibre_index: heapless::String<{ crate::catalog::CATALOG_VOLUME_BYTES }>,
}

fn append_library_string<const N: usize>(out: &mut heapless::String<N>, text: &str) {
    append_owned_text(out, text);
}

/// Push a character while retaining the last N UTF-8 bytes, not the first N.
fn push_library_suffix<const N: usize>(suffix: &mut heapless::String<N>, ch: char) {
    if suffix.push(ch).is_ok() {
        return;
    }
    while suffix.len() + ch.len_utf8() > N {
        let first = suffix.as_str().chars().next().unwrap();
        let mut shifted = heapless::String::new();
        let _ = shifted.push_str(&suffix.as_str()[first.len_utf8()..]);
        *suffix = shifted;
    }
    let _ = suffix.push(ch);
}

impl LibraryMetadataCollector {
    fn title_text(&mut self, raw: &str, decode_entities: bool) {
        let mut at = 0;
        while at < raw.len() {
            let Some((mut ch, len)) = next_text_char(&raw[at..], decode_entities) else {
                break;
            };
            at += len;
            if is_html_space(ch) {
                if self.title_space || self.title_prefix_is_empty() {
                    continue;
                }
                ch = ' ';
                self.title_space = true;
            } else {
                self.title_space = false;
            }
            if let Some(prefix) = self.result.title.as_mut() {
                if !self.title_overflow && prefix.push(ch).is_err() {
                    self.title_overflow = true;
                }
            }
            push_library_suffix(&mut self.result.title_suffix, ch);
            self.title_len = self.title_len.saturating_add(ch.len_utf8() as u8);
        }
    }

    fn title_prefix_is_empty(&self) -> bool {
        self.result
            .title
            .as_ref()
            .is_none_or(|title| title.is_empty())
            && self.result.title_suffix.is_empty()
    }

    fn finish_capture(&mut self) {
        match self.capture {
            LibraryCapture::Title => {
                let mut prefix_len = 0;
                if let Some(prefix) = self.result.title.as_mut() {
                    prefix.truncate(prefix.trim_end().len());
                    prefix_len = prefix.len();
                    if prefix.is_empty() {
                        self.result.title = None;
                    } else {
                        self.title_done = true;
                    }
                }
                self.result.title_len = self.title_len.saturating_sub(u8::from(self.title_space));
                // Trailing whitespace can overflow a prefix that already holds
                // the whole title; trimmed, it leaves nothing for an ending.
                if self.title_overflow && usize::from(self.result.title_len) > prefix_len {
                    let len = self.result.title_suffix.trim_end().len();
                    self.result.title_suffix.truncate(len);
                } else {
                    self.result.title_suffix.clear();
                }
            }
            LibraryCapture::Collection => {
                let name = self.capture_text.trim();
                if !name.is_empty() {
                    if let Some(collection) =
                        library_collection_slot(&mut self.collections, self.capture_id.as_str())
                    {
                        if collection.name.is_empty() {
                            let taken = append_owned_text_until_full(&mut collection.name, name);
                            collection.name_truncated = taken < name.len();
                        }
                    }
                }
            }
            LibraryCapture::CollectionType | LibraryCapture::Position => {
                if let Some(refines) = self.capture_refines.strip_prefix('#') {
                    let value = self.capture_text.trim();
                    if let Some(collection) =
                        library_collection_slot(&mut self.collections, refines)
                    {
                        match self.capture {
                            LibraryCapture::CollectionType
                                if collection.kind == LibraryCollectionKind::Unknown
                                    && !value.is_empty() =>
                            {
                                collection.kind = if value.eq_ignore_ascii_case("series") {
                                    LibraryCollectionKind::Series
                                } else {
                                    LibraryCollectionKind::Other
                                };
                            }
                            LibraryCapture::Position
                                if collection.position.is_empty()
                                    && value.len() <= crate::catalog::CATALOG_VOLUME_BYTES =>
                            {
                                append_library_string(&mut collection.position, value);
                            }
                            _ => {}
                        }
                    }
                }
            }
            LibraryCapture::None => {}
        }
        self.capture = LibraryCapture::None;
        self.capture_text.clear();
    }

    fn handle(&mut self, event: TokEvent<'_>) -> Result<(), EpubError> {
        match event {
            TokEvent::StartTag(tag) if tag_name_is(tag, "metadata") => {
                self.in_metadata = !tag.trim_end().ends_with('/');
            }
            TokEvent::EndTag(tag) if tag_name_is(tag, "metadata") => {
                self.in_metadata = false;
            }
            TokEvent::StartTag(tag)
                if self.in_metadata && !self.title_done && tag_name_is(tag, "title") =>
            {
                self.result.title = Some(heapless::String::new());
                self.result.title_suffix.clear();
                self.title_overflow = false;
                self.title_space = false;
                self.title_len = 0;
                self.capture = LibraryCapture::Title;
            }
            TokEvent::StartTag(tag) if self.in_metadata && tag_name_is(tag, "meta") => {
                if let (Some(name), Some(content)) =
                    (attr_value(tag, "name"), attr_value(tag, "content"))
                {
                    if name.eq_ignore_ascii_case("calibre:series") && self.calibre_series.is_empty()
                    {
                        let content = content.trim();
                        let taken = append_owned_text_until_full(&mut self.calibre_series, content);
                        self.calibre_series_truncated = taken < content.len();
                    } else if name.eq_ignore_ascii_case("calibre:series_index")
                        && self.calibre_index.is_empty()
                        && content.trim().len() <= crate::catalog::CATALOG_VOLUME_BYTES
                    {
                        append_library_string(&mut self.calibre_index, content.trim());
                    }
                }
                if !tag.trim_end().ends_with('/') {
                    self.capture = match attr_value(tag, "property") {
                        Some("belongs-to-collection") => LibraryCapture::Collection,
                        Some("collection-type") => LibraryCapture::CollectionType,
                        Some("group-position") => LibraryCapture::Position,
                        _ => LibraryCapture::None,
                    };
                    self.capture_text.clear();
                    self.capture_refines.clear();
                    self.capture_id.clear();
                    if let Some(id) = attr_value(tag, "id") {
                        append_library_string(&mut self.capture_id, id);
                    }
                    if let Some(refines) = attr_value(tag, "refines") {
                        append_library_string(&mut self.capture_refines, refines);
                    }
                }
            }
            TokEvent::EndTag(tag) if tag_name_is(tag, "meta") && self.in_metadata => {
                self.finish_capture();
            }
            TokEvent::EndTag(tag)
                if tag_name_is(tag, "title")
                    && self.in_metadata
                    && self.capture == LibraryCapture::Title =>
            {
                self.finish_capture();
            }
            TokEvent::Text(text) if self.capture == LibraryCapture::Title => {
                self.title_text(text, true);
            }
            TokEvent::Cdata(text) if self.capture == LibraryCapture::Title => {
                self.title_text(text, false);
            }
            TokEvent::Text(text) if self.capture != LibraryCapture::None => {
                append_library_string(&mut self.capture_text, text);
            }
            TokEvent::Cdata(text) if self.capture != LibraryCapture::None => {
                append_owned_text_until_full_inner(&mut self.capture_text, text, false);
            }
            TokEvent::TagOverflow { tag, .. }
                if tag_name_is(tag, "title") || tag_name_is(tag, "metadata") =>
            {
                return Err(EpubError::MetadataTooLarge);
            }
            // Oversized unrelated <meta> attributes are common in Calibre
            // books. Dropping such a tag must not discard an earlier title.
            _ => {}
        }
        Ok(())
    }

    fn finish(mut self) -> LibraryMetadata {
        // A truncated XML stream may have delivered Text without a closing
        // </dc:title>. Such text was never a complete metadata title.
        if !self.title_done {
            self.result.title = None;
            self.result.title_suffix.clear();
            self.result.title_len = 0;
        }
        let mut collection_name_truncated = false;
        if let Some(collection) = self
            .collections
            .iter()
            .find(|entry| entry.kind == LibraryCollectionKind::Series && !entry.name.is_empty())
        {
            self.result.series = collection.name.clone();
            collection_name_truncated = collection.name_truncated;
            if let Some(volume) = validated_volume(collection.position.as_str()) {
                self.result.volume = volume;
            }
        }
        // Do not attach an index from a different Calibre series to an
        // EPUB 3 collection. If both assert names, they must agree.
        let calibre_index_matches = self.result.series.is_empty()
            || (!collection_name_truncated
                && !self.calibre_series_truncated
                && self
                    .result
                    .series
                    .eq_ignore_ascii_case(self.calibre_series.as_str()));
        if self.result.series.is_empty() {
            self.result.series = self.calibre_series;
        }
        if self.result.volume.is_empty() && calibre_index_matches {
            if let Some(volume) = validated_volume(self.calibre_index.as_str()) {
                self.result.volume = volume;
            }
        }
        if self.result.volume.is_empty() {
            let title_end = if self.result.title_suffix.is_empty() {
                self.result.title.as_ref().map(|x| x.as_str()).unwrap_or("")
            } else {
                self.result.title_suffix.as_str()
            };
            // A marker followed by a subtitle or a bracketed note sits in the
            // stored prefix, outside the 24-byte ending of a long title. The
            // prefix may end inside a number, so only a complete one counts.
            let prefix = self.result.title.as_ref().map(|x| x.as_str()).unwrap_or("");
            if let Some(volume) =
                explicit_volume(title_end).or_else(|| explicit_volume_before_cut(prefix))
            {
                self.result.volume = volume;
            }
        }
        self.result
    }
}

/// Accept only unsigned decimal series positions; never invent a volume from
/// an unrelated number or a prose-valued group-position.
fn validated_volume(
    value: &str,
) -> Option<heapless::String<{ crate::catalog::CATALOG_VOLUME_BYTES }>> {
    let value = value.trim();
    if value.len() > crate::catalog::CATALOG_VOLUME_BYTES || value.is_empty() {
        return None;
    }
    let mut whole = 0;
    let mut fractional = 0;
    let mut dot = false;
    for byte in value.bytes() {
        match byte {
            b'0'..=b'9' if !dot => whole += 1,
            b'0'..=b'9' => fractional += 1,
            b'.' if !dot => dot = true,
            _ => return None,
        }
    }
    if whole == 0 || (dot && fractional == 0) {
        return None;
    }
    let mut volume = heapless::String::new();
    volume.push_str(value).ok()?;
    Some(volume)
}

/// Explicit volume markers, for titles and filenames: "Vol. 3", "Volume 03",
/// "Book 3", at the end or followed by a subtitle (": Mist", " - Mist") or a
/// bracketed note ("(light novel)"). A bare number (including a year or a
/// series name such as "86") does not qualify. The rightmost marker wins.
pub fn explicit_volume(
    value: &str,
) -> Option<heapless::String<{ crate::catalog::CATALOG_VOLUME_BYTES }>> {
    let value = value.trim_end_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, ')' | ']' | '}' | '.' | '!' | '?')
    });
    volume_marker(value, true)
}

/// Applies [`explicit_volume`] to text cut at a byte budget, such as the
/// stored 64-byte prefix of a longer title. Its end is not the title's end,
/// so a number reaching it may have lost digits ("Vol. 1" of "Vol. 12"). Only
/// a number followed by a subtitle or a bracketed note inside the text counts.
fn explicit_volume_before_cut(
    value: &str,
) -> Option<heapless::String<{ crate::catalog::CATALOG_VOLUME_BYTES }>> {
    volume_marker(value, false)
}

fn volume_marker(
    value: &str,
    number_may_end_text: bool,
) -> Option<heapless::String<{ crate::catalog::CATALOG_VOLUME_BYTES }>> {
    for (index, _) in value.char_indices().rev() {
        if index != 0
            && value[..index]
                .chars()
                .last()
                .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let tail = &value[index..];
        for marker in ["volume", "vol.", "vol", "book"] {
            let Some(prefix) = tail.get(..marker.len()) else {
                continue;
            };
            if !prefix.eq_ignore_ascii_case(marker) {
                continue;
            }
            let rest = &tail[marker.len()..];
            if marker == "book" && !rest.chars().next().is_some_and(char::is_whitespace) {
                continue;
            }
            let rest =
                rest.trim_start_matches(|ch: char| ch.is_whitespace() || ch == ':' || ch == '#');
            let end = rest
                .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
                .unwrap_or(rest.len());
            let (digits, after) = rest.split_at(end);
            if !ends_volume_number(after) || (!number_may_end_text && after.trim_start().is_empty())
            {
                continue;
            }
            if let Some(volume) = validated_volume(digits.trim_end_matches('.')) {
                return Some(volume);
            }
        }
    }
    None
}

/// What may follow a volume number: nothing, a subtitle after `:` or a
/// spaced dash, or a bracketed note. "12X" or "2-in-1" is not a volume.
fn ends_volume_number(after: &str) -> bool {
    let trimmed = after.trim_start();
    trimmed.is_empty()
        || trimmed.starts_with([':', '(', '['])
        || (trimmed.len() < after.len()
            && ["- ", "\u{2013} ", "\u{2014} "]
                .iter()
                .any(|dash| trimmed.starts_with(dash)))
}

/// Scan only OPF metadata. The 256 KiB decompressed-size limit and XML
/// tokenizer bounds still apply, but title tails are not discarded at 256 B.
#[inline(never)]
pub fn parse_opf_library_metadata_streamed<R>(mut replay: R) -> Result<LibraryMetadata, EpubError>
where
    R: FnMut(&mut dyn FnMut(&[u8]) -> Result<(), EpubError>) -> Result<(), EpubError>,
{
    const MAX_METADATA_OPF_BYTES: usize = 256 * 1024;
    let mut tokenizer = StreamingXmlTokenizer::new();
    let mut collector = LibraryMetadataCollector::default();
    let mut bytes = 0usize;
    replay(&mut |chunk| {
        bytes = bytes
            .checked_add(chunk.len())
            .ok_or(EpubError::MetadataTooLarge)?;
        if bytes > MAX_METADATA_OPF_BYTES {
            return Err(EpubError::MetadataTooLarge);
        }
        tokenizer.feed(chunk, &mut |event| collector.handle(event))
    })?;
    tokenizer.finish(&mut |event| collector.handle(event))?;
    Ok(collector.finish())
}

/// How a manifest item can be the package's cover image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoverItem {
    /// It carries the `cover-image` property.
    Declared,
    /// It is an image whose id or path says cover.
    Named,
}

/// Whether a manifest item can be the cover image. The first declared item
/// is the cover, and with none declared the first named one is.
fn manifest_cover_item(
    id: &str,
    href: &str,
    media_type: &str,
    properties: &str,
) -> Option<CoverItem> {
    let declared = properties
        .split_ascii_whitespace()
        .any(|prop| prop == "cover-image");
    if declared {
        Some(CoverItem::Declared)
    } else if media_type.starts_with("image/")
        && (id.eq_ignore_ascii_case("cover") || href.to_ascii_lowercase_contains("cover"))
    {
        Some(CoverItem::Named)
    } else {
        None
    }
}

/// Outcome of scanning an OPF package for its cover image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpfCover<T> {
    /// The package names this cover item.
    Found(T),
    /// The whole manifest was scanned without an overflow and names no cover item.
    None,
    /// A `manifest` or `item` tag overflowed the tokenizer buffer before a
    /// `cover-image` item was found, so the scan cannot prove the book has no cover.
    Unknown,
}

/// Finds the package's cover image, the one [`parse_opf_streamed`] reports,
/// in one pass that keeps nothing else. `keep` is handed the href of each
/// item that may be the cover, and what it returns for the cover comes back.
/// With no arena to fill, a package of any length gives a whole answer unless
/// a `manifest` or `item` tag overflows the tokenizer buffer before a declared
/// `cover-image` item is found, in which case it returns [`OpfCover::Unknown`].
#[inline(never)]
pub fn find_opf_cover_streamed<R, T>(
    mut replay: R,
    mut keep: impl FnMut(&str) -> T,
) -> Result<OpfCover<T>, EpubError>
where
    R: FnMut(&mut dyn FnMut(&[u8]) -> Result<(), EpubError>) -> Result<(), EpubError>,
{
    let mut tokenizer = StreamingXmlTokenizer::new();
    let mut in_manifest = false;
    let mut overflow = false;
    let mut declared = None;
    let mut named = None;
    let mut handle = |event: TokEvent<'_>| {
        match event {
            TokEvent::StartTag(tag) if tag_name_is(tag, "manifest") => {
                in_manifest = !tag.ends_with('/');
            }
            TokEvent::EndTag(tag) if tag_name_is(tag, "manifest") => in_manifest = false,
            TokEvent::StartTag(tag) if in_manifest && tag_name_is(tag, "item") => {
                if let (Some(id), Some(href)) = (attr_value(tag, "id"), attr_value(tag, "href")) {
                    let media_type = attr_value(tag, "media-type").unwrap_or("");
                    let properties = attr_value(tag, "properties").unwrap_or("");
                    match manifest_cover_item(id, href, media_type, properties) {
                        Some(CoverItem::Declared) if declared.is_none() => {
                            declared = Some(keep(href));
                        }
                        Some(CoverItem::Named) if named.is_none() => named = Some(keep(href)),
                        _ => {}
                    }
                }
            }
            TokEvent::TagOverflow { tag, is_end, .. } => {
                if tag_name_is(tag, "manifest") {
                    if is_end {
                        in_manifest = false;
                    } else if declared.is_none() {
                        overflow = true;
                    }
                } else if in_manifest && !is_end && tag_name_is(tag, "item") && declared.is_none() {
                    overflow = true;
                }
            }
            _ => {}
        }
        Ok::<(), EpubError>(())
    };
    // `finish` emits TagOverflow for an unclosed oversized tag at EOF.
    replay(&mut |chunk| tokenizer.feed(chunk, &mut handle))?;
    tokenizer.finish(&mut handle)?;
    Ok(if overflow {
        OpfCover::Unknown
    } else if let Some(cover) = declared.or(named) {
        OpfCover::Found(cover)
    } else {
        OpfCover::None
    })
}

/// Compatibility helper for callers that only need the historical title.
#[inline(never)]
pub fn parse_opf_metadata_streamed<R>(replay: R) -> Result<Option<heapless::String<64>>, EpubError>
where
    R: FnMut(&mut dyn FnMut(&[u8]) -> Result<(), EpubError>) -> Result<(), EpubError>,
{
    Ok(parse_opf_library_metadata_streamed(replay)?.title)
}

/// Parse an OPF held whole in memory. Thin wrapper over
/// [`parse_opf_streamed`], so slice and streamed callers share one parser.
pub fn parse_opf<'a>(
    opf_xml: &[u8],
    arena: &'a mut [u8],
    book_id: BookId,
    source_path: &'a str,
    byte_size: u32,
    opf_path: &'a str,
) -> Result<EpubPackage<'a>, EpubError> {
    parse_opf_streamed(
        |feed| feed(opf_xml),
        arena,
        book_id,
        source_path,
        byte_size,
        opf_path,
    )
}

/// Parse an OPF package document of any size in bounded memory.
///
/// `replay` streams the whole OPF (as decoded bytes, in any chunking) into
/// the callback it is given; it is called two or three times. The first
/// pass records which manifest ids the spine uses; the second keeps only
/// those manifest items (plus nav/NCX/cover) and resolves the spine; a
/// third runs only for OPFs whose spine resolves to nothing, falling back
/// to manifest order. Every string the package refers to is copied into
/// `arena` (`EpubPackage::opf_text` then views it), so the OPF itself never
/// has to fit in RAM. A spine longer than `MAX_SPINE_ITEMS` or an arena
/// that runs out marks the package `spine_truncated` instead of silently
/// dropping chapters.
///
/// Never inlined: its tokenizer, spine filter and manifest table are
/// several KB, and must be popped before the caller streams chapters on the
/// deepest stack path of the EPUB build.
#[inline(never)]
pub fn parse_opf_streamed<'a, R>(
    mut replay: R,
    arena: &'a mut [u8],
    book_id: BookId,
    source_path: &'a str,
    byte_size: u32,
    opf_path: &'a str,
) -> Result<EpubPackage<'a>, EpubError>
where
    R: FnMut(&mut dyn FnMut(&[u8]) -> Result<(), EpubError>) -> Result<(), EpubError>,
{
    // Pass 1: one slot per itemref, in spine order, holding its idref's hash
    // until the manifest item it names is found.
    let top = arena.len().min(u16::MAX as usize);
    let capacity = spine_capacity(arena.len());
    let mut slots = 0usize;
    let mut spine_overflow = false;
    let mut tokenizer = StreamingXmlTokenizer::new();
    {
        let mut in_spine = false;
        let arena = &mut *arena;
        replay(&mut |chunk| {
            tokenizer.feed(chunk, &mut |event| {
                match event {
                    TokEvent::StartTag(tag) if tag_name_is(tag, "spine") => {
                        in_spine = !tag.trim_end().ends_with('/');
                    }
                    TokEvent::EndTag(tag) if tag_name_is(tag, "spine") => in_spine = false,
                    TokEvent::StartTag(tag) if in_spine && tag_name_is(tag, "itemref") => {
                        if let Some(idref) = attr_value(tag, "idref") {
                            if slots == capacity {
                                spine_overflow = true;
                            } else {
                                SpineSlot::unresolved(id_hash48(idref)).write(arena, slots);
                                slots += 1;
                            }
                        }
                    }
                    TokEvent::TagOverflow { tag, .. }
                        if in_spine || tag_name_is(tag, "itemref") || tag_name_is(tag, "spine") =>
                    {
                        spine_overflow = true;
                    }
                    _ => {}
                }
                Ok::<(), EpubError>(())
            })
        })?;
        tokenizer.finish(&mut |event| {
            if matches!(
                event,
                TokEvent::TagOverflow { tag, .. }
                    if in_spine || tag_name_is(tag, "itemref") || tag_name_is(tag, "spine")
            ) {
                spine_overflow = true;
            }
            Ok::<(), EpubError>(())
        })?;
        if in_spine {
            spine_overflow = true;
        }
    }

    let mut package = EpubPackage {
        meta: BookMeta {
            id: book_id,
            title: "Untitled",
            author: "Unknown Author",
            source_path,
            byte_size,
            source: BookSource::MicroSd,
            cover_status: CoverStatus::Missing,
        },
        opf_text: "",
        opf_path,
        text_reference_href: None,
        language: None,
        cover_page_href: None,
        nav_href: None,
        ncx_href: None,
        cover_href: None,
        spine_truncated: false,
        spine: Spine::empty(),
    };

    let summary = {
        let mut collector = OpfCollector::new(arena, slots);
        for fallback in [false, true] {
            if fallback && collector.resolved_slots() > 0 {
                break;
            }
            collector.begin_pass(fallback);
            tokenizer = StreamingXmlTokenizer::new();
            replay(&mut |chunk| {
                tokenizer.feed(chunk, &mut |event| {
                    collector.handle(event);
                    Ok::<(), EpubError>(())
                })
            })?;
            tokenizer.finish(&mut |event| {
                collector.handle(event);
                Ok::<(), EpubError>(())
            })?;
        }
        collector.compact_slots();
        collector.summary()
    };

    let arena: &'a [u8] = arena;
    package.spine = Spine {
        arena: &arena[..top],
        len: summary.slots,
        interned: summary.interned,
    };
    let text = core::str::from_utf8(&arena[..summary.len]).map_err(|_| EpubError::Utf8)?;
    package.opf_text = text;
    if let Some(title) = summary.title {
        package.meta.title = title.of(text);
    }
    if let Some(author) = summary.author {
        package.meta.author = author.of(text);
    }
    package.language = summary.language.map(|span| span.of(text));
    package.text_reference_href = summary
        .text_reference
        .or(summary.start_reference)
        .map(|span| strip_fragment(span.of(text)));
    package.cover_page_href = summary
        .cover_reference
        .map(|span| strip_fragment(span.of(text)));
    package.nav_href = summary.nav.map(|span| span.of(text));
    package.ncx_href = summary.ncx.map(|span| span.of(text));
    package.cover_href = summary.cover.map(|span| span.of(text));
    package.meta.cover_status = if summary.any_cover {
        CoverStatus::Present
    } else {
        CoverStatus::Missing
    };
    package.spine_truncated = if summary.used_fallback {
        summary.lost
    } else {
        spine_overflow || summary.lost
    };
    Ok(package)
}

/// Bytes a spine slot takes at the top of the OPF arena.
pub const SPINE_SLOT_BYTES: usize = 8;
/// Arena room kept per slot for its href, so a huge spine cannot crowd the
/// strings out entirely: items past it are flagged lost instead.
pub const SPINE_MIN_HREF_ROOM: usize = 16;
/// Maximum spine items an OPF arena of `arena_len` bytes can hold without
/// starving href storage, clamped by `MAX_SPINE_ITEMS`.
pub const fn spine_capacity(arena_len: usize) -> usize {
    let top = if arena_len < u16::MAX as usize {
        arena_len
    } else {
        u16::MAX as usize
    };
    let cap = top / (SPINE_SLOT_BYTES + SPINE_MIN_HREF_ROOM);
    if MAX_SPINE_ITEMS < cap {
        MAX_SPINE_ITEMS
    } else {
        cap
    }
}
/// Marks a slot whose manifest item has not been seen yet.
const SLOT_UNRESOLVED: u8 = 0xFE;

/// 48 bits of FNV-1a 64 over a manifest id. Pass 1 keeps the itemrefs' ids
/// only as these; a manifest item claims every slot with its hash. Two of a
/// book's ids sharing one is a ~1e-9 chance.
fn id_hash48(id: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash & 0xFFFF_FFFF_FFFF
}

/// One spine item's slot. Unresolved, its first six bytes are the idref's
/// hash; resolved, the first four are the href span.
#[derive(Clone, Copy)]
struct SpineSlot {
    hash: u64,
    href: Span,
    media_type: u8,
    properties: u8,
}

impl SpineSlot {
    fn unresolved(hash: u64) -> Self {
        Self {
            hash,
            href: Span::default(),
            media_type: SLOT_UNRESOLVED,
            properties: SLOT_UNRESOLVED,
        }
    }

    fn is_resolved(&self) -> bool {
        self.media_type != SLOT_UNRESOLVED
    }

    fn at(arena_top: usize, index: usize) -> usize {
        arena_top - (index + 1) * SPINE_SLOT_BYTES
    }

    fn read(arena: &[u8], index: usize) -> Self {
        let top = arena.len().min(u16::MAX as usize);
        let at = Self::at(top, index);
        let bytes = &arena[at..at + SPINE_SLOT_BYTES];
        let media_type = bytes[6];
        let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        if media_type == SLOT_UNRESOLVED {
            let mut hash = [0u8; 8];
            hash[..6].copy_from_slice(&bytes[..6]);
            Self::unresolved(u64::from_le_bytes(hash))
        } else {
            Self {
                hash: 0,
                href: Span {
                    off: word(0),
                    len: word(2),
                },
                media_type,
                properties: bytes[7],
            }
        }
    }

    fn write(&self, arena: &mut [u8], index: usize) {
        let top = arena.len().min(u16::MAX as usize);
        let at = Self::at(top, index);
        let bytes = &mut arena[at..at + SPINE_SLOT_BYTES];
        if self.is_resolved() {
            bytes[0..2].copy_from_slice(&self.href.off.to_le_bytes());
            bytes[2..4].copy_from_slice(&self.href.len.to_le_bytes());
            bytes[4..6].fill(0);
        } else {
            bytes[..6].copy_from_slice(&self.hash.to_le_bytes()[..6]);
        }
        bytes[6] = self.media_type;
        bytes[7] = self.properties;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpfCapture {
    None,
    Title,
    Author,
    Language,
}

struct OpfSummary {
    len: usize,
    slots: usize,
    interned: [Span; OPF_INTERNED_VALUES],
    title: Option<Span>,
    author: Option<Span>,
    language: Option<Span>,
    text_reference: Option<Span>,
    start_reference: Option<Span>,
    cover_reference: Option<Span>,
    nav: Option<Span>,
    ncx: Option<Span>,
    cover: Option<Span>,
    any_cover: bool,
    lost: bool,
    used_fallback: bool,
}

/// Strings grow up from the arena's bottom; the spine slots sit at its top.
/// Media types and properties repeat across items, so each distinct value is
/// stored once (up to this many) and slots refer to it by index.
const OPF_INTERNED_VALUES: usize = 8;
const OPF_NO_INTERNED: u8 = u8::MAX;

/// Second/third-pass state: copies the strings the package needs into the
/// arena and fills the spine slots pass 1 laid out, as the manifest items
/// they name stream by.
struct OpfCollector<'b> {
    arena: &'b mut [u8],
    len: usize,
    /// Spine slots in use; they occupy the arena's top.
    slots: usize,
    fallback: bool,
    in_manifest: bool,
    in_spine: bool,
    in_guide: bool,
    capture: OpfCapture,
    capture_text: heapless::String<256>,
    title: Option<Span>,
    author: Option<Span>,
    language: Option<Span>,
    text_reference: Option<Span>,
    start_reference: Option<Span>,
    cover_reference: Option<Span>,
    nav: Option<Span>,
    ncx: Option<Span>,
    cover: Option<Span>,
    image_cover: Option<Span>,
    any_cover: bool,
    interned: Vec<Span, OPF_INTERNED_VALUES>,
    lost: bool,
    ambiguous_item_overflow: bool,
}

impl<'b> OpfCollector<'b> {
    fn new(arena: &'b mut [u8], slots: usize) -> Self {
        Self {
            arena,
            len: 0,
            slots,
            fallback: false,
            in_manifest: false,
            in_spine: false,
            in_guide: false,
            capture: OpfCapture::None,
            capture_text: heapless::String::new(),
            title: None,
            author: None,
            language: None,
            text_reference: None,
            start_reference: None,
            cover_reference: None,
            nav: None,
            ncx: None,
            cover: None,
            image_cover: None,
            any_cover: false,
            interned: Vec::new(),
            lost: false,
            ambiguous_item_overflow: false,
        }
    }

    fn begin_pass(&mut self, fallback: bool) {
        self.fallback = fallback;
        if fallback {
            // Nothing resolved: the spine is rebuilt in manifest order.
            self.slots = 0;
            self.lost = false;
        }
        self.ambiguous_item_overflow = false;
        self.in_manifest = false;
        self.in_spine = false;
        self.in_guide = false;
        self.capture = OpfCapture::None;
    }

    fn summary(&self) -> OpfSummary {
        let mut interned = [Span::default(); OPF_INTERNED_VALUES];
        interned[..self.interned.len()].copy_from_slice(&self.interned);
        OpfSummary {
            len: self.len,
            slots: self.slots,
            interned,
            title: self.title,
            author: self.author,
            language: self.language,
            text_reference: self.text_reference,
            start_reference: self.start_reference,
            cover_reference: self.cover_reference,
            nav: self.nav,
            ncx: self.ncx,
            cover: self.cover.or(self.image_cover),
            any_cover: self.any_cover,
            lost: self.lost,
            used_fallback: self.fallback,
        }
    }

    fn text(&self, span: Span) -> &str {
        let start = span.off as usize;
        core::str::from_utf8(&self.arena[start..start + span.len as usize]).unwrap_or("")
    }

    fn top(&self) -> usize {
        self.arena.len().min(u16::MAX as usize)
    }

    fn capacity(&self) -> usize {
        spine_capacity(self.arena.len())
    }

    /// Where the spine slots begin; strings must stay below it.
    fn slots_start(&self) -> usize {
        self.top() - self.slots * SPINE_SLOT_BYTES
    }

    fn push(&mut self, text: &str) -> Option<Span> {
        let end = self.len + text.len();
        if end > self.slots_start() {
            self.lost = true;
            return None;
        }
        self.arena[self.len..end].copy_from_slice(text.as_bytes());
        let span = Span {
            off: self.len as u16,
            len: text.len() as u16,
        };
        self.len = end;
        Some(span)
    }

    /// Media types and properties repeat across every item; store each
    /// distinct value once and refer to it by index.
    fn intern(&mut self, text: &str) -> Option<u8> {
        if text.is_empty() {
            return Some(OPF_NO_INTERNED);
        }
        if let Some(index) = self
            .interned
            .iter()
            .position(|span| self.text(*span) == text)
        {
            return Some(index as u8);
        }
        if self.interned.is_full() {
            return Some(OPF_NO_INTERNED);
        }
        let span = self.push(text)?;
        let _ = self.interned.push(span);
        Some((self.interned.len() - 1) as u8)
    }

    fn resolved_slots(&self) -> usize {
        (0..self.slots)
            .filter(|index| SpineSlot::read(self.arena, *index).is_resolved())
            .count()
    }

    /// Drops slots no manifest item filled (an itemref naming nothing),
    /// keeping spine order.
    fn compact_slots(&mut self) {
        if self.ambiguous_item_overflow && self.resolved_slots() < self.slots {
            self.lost = true;
        }
        let mut kept = 0;
        for index in 0..self.slots {
            let slot = SpineSlot::read(self.arena, index);
            if slot.is_resolved() {
                slot.write(self.arena, kept);
                kept += 1;
            }
        }
        self.slots = kept;
    }

    /// Adds a resolved slot below the existing ones (the manifest-order
    /// fallback), if the strings leave room.
    fn push_slot(&mut self, slot: SpineSlot) -> bool {
        if self.slots >= self.capacity() || self.slots_start() < self.len + SPINE_SLOT_BYTES {
            self.lost = true;
            return false;
        }
        self.slots += 1;
        slot.write(self.arena, self.slots - 1);
        true
    }

    fn handle(&mut self, event: TokEvent<'_>) {
        match event {
            TokEvent::StartTag(tag) => {
                let self_closing = tag.ends_with('/');
                if tag_name_is(tag, "manifest") {
                    self.in_manifest = !self_closing;
                } else if tag_name_is(tag, "spine") {
                    self.in_spine = !self_closing;
                } else if tag_name_is(tag, "guide") {
                    self.in_guide = !self_closing;
                } else if self.in_manifest && tag_name_is(tag, "item") {
                    self.handle_item(tag);
                } else if self.in_guide && tag_name_is(tag, "reference") {
                    if !self.fallback {
                        self.handle_reference(tag);
                    }
                } else if !self_closing && !self.fallback {
                    if self.title.is_none() && tag_name_is(tag, "title") {
                        self.capture = OpfCapture::Title;
                        self.capture_text.clear();
                    } else if self.author.is_none() && tag_name_is(tag, "creator") {
                        self.capture = OpfCapture::Author;
                        self.capture_text.clear();
                    } else if self.language.is_none() && tag_name_is(tag, "language") {
                        self.capture = OpfCapture::Language;
                        self.capture_text.clear();
                    }
                }
            }
            TokEvent::EndTag(tag) => {
                if tag_name_is(tag, "manifest") {
                    self.in_manifest = false;
                } else if tag_name_is(tag, "spine") {
                    self.in_spine = false;
                } else if tag_name_is(tag, "guide") {
                    self.in_guide = false;
                } else if self.capture != OpfCapture::None
                    && (tag_name_is(tag, "title")
                        || tag_name_is(tag, "creator")
                        || tag_name_is(tag, "language"))
                {
                    let mut value = heapless::String::<256>::new();
                    let _ = value.push_str(self.capture_text.as_str().trim());
                    let span = if value.is_empty() {
                        None
                    } else {
                        self.push(value.as_str())
                    };
                    match self.capture {
                        OpfCapture::Title => self.title = span,
                        OpfCapture::Author => self.author = span,
                        OpfCapture::Language => self.language = span,
                        OpfCapture::None => {}
                    }
                    self.capture = OpfCapture::None;
                }
            }
            TokEvent::Text(text) => {
                if self.capture != OpfCapture::None {
                    append_owned_text(&mut self.capture_text, text);
                }
            }
            TokEvent::Cdata(text) => {
                if self.capture != OpfCapture::None {
                    append_owned_text_until_full_inner(&mut self.capture_text, text, false);
                }
            }
            TokEvent::TagOverflow { tag, .. } => {
                if tag_name_is(tag, "itemref")
                    || tag_name_is(tag, "manifest")
                    || tag_name_is(tag, "spine")
                {
                    self.lost = true;
                } else if tag_name_is(tag, "item") {
                    if self.fallback {
                        if overflow_item_may_be_reading(tag, self.fallback) {
                            self.lost = true;
                        }
                    } else if let Some(id) = attr_value(tag, "id") {
                        let hash = id_hash48(id);
                        let matches_unresolved = (0..self.slots).any(|index| {
                            let slot = SpineSlot::read(self.arena, index);
                            !slot.is_resolved() && slot.hash == hash
                        });
                        if matches_unresolved {
                            self.lost = true;
                        }
                    } else if overflow_item_may_be_reading(tag, self.fallback) {
                        self.ambiguous_item_overflow = true;
                    }
                } else if self.in_guide && tag_name_is(tag, "reference") && !self.fallback {
                    self.handle_reference(tag);
                }
            }
            TokEvent::MarkupBoundary => {}
        }
    }

    fn handle_item(&mut self, tag: &str) {
        let Some(id) = attr_value(tag, "id") else {
            return;
        };
        let Some(href) = attr_value(tag, "href") else {
            return;
        };
        let media_type = attr_value(tag, "media-type").unwrap_or("");
        let properties = attr_value(tag, "properties").unwrap_or("");
        if self.fallback {
            if !manifest_item_is_reading_candidate(href, media_type, properties) {
                return;
            }
            let (Some(href), Some(media_type), Some(properties)) = (
                self.push(href),
                self.intern(media_type),
                self.intern(properties),
            ) else {
                return;
            };
            self.push_slot(SpineSlot {
                hash: 0,
                href,
                media_type,
                properties,
            });
            return;
        }
        let is_nav = properties
            .split_ascii_whitespace()
            .any(|prop| prop == "nav");
        let is_ncx =
            media_type.eq_ignore_ascii_case("application/x-dtbncx+xml") || href.ends_with(".ncx");
        let cover = manifest_cover_item(id, href, media_type, properties);
        let names_cover = id == "cover" || href.contains("cover");
        if names_cover || cover == Some(CoverItem::Declared) {
            self.any_cover = true;
        }
        if is_nav && self.nav.is_none() {
            self.nav = self.push(href);
        }
        if is_ncx && self.ncx.is_none() {
            self.ncx = self.push(href);
        }
        match cover {
            Some(CoverItem::Declared) if self.cover.is_none() => self.cover = self.push(href),
            Some(CoverItem::Named) if self.image_cover.is_none() => {
                self.image_cover = self.push(href);
            }
            _ => {}
        }
        // Fill every spine slot that names this item (a spine may list an
        // item twice); its strings are stored once.
        let hash = id_hash48(id);
        let mut resolved: Option<SpineSlot> = None;
        for index in 0..self.slots {
            let slot = SpineSlot::read(self.arena, index);
            if slot.is_resolved() || slot.hash != hash {
                continue;
            }
            let fill = match resolved {
                Some(fill) => fill,
                None => {
                    let (Some(href), Some(media_type), Some(properties)) = (
                        self.push(href),
                        self.intern(media_type),
                        self.intern(properties),
                    ) else {
                        return;
                    };
                    let fill = SpineSlot {
                        hash: 0,
                        href,
                        media_type,
                        properties,
                    };
                    resolved = Some(fill);
                    fill
                }
            };
            fill.write(self.arena, index);
        }
    }

    fn handle_reference(&mut self, tag: &str) {
        let Some(href) = attr_value(tag, "href").or_else(|| attr_value_prefix(tag, "href")) else {
            return;
        };
        let href = strip_fragment(href);
        if self.text_reference.is_none() && attr_word_eq(tag, "type", "text") {
            self.text_reference = self.push(href);
        } else if self.start_reference.is_none() && attr_word_eq(tag, "type", "start") {
            self.start_reference = self.push(href);
        } else if self.cover_reference.is_none() && attr_word_eq(tag, "type", "cover") {
            self.cover_reference = self.push(href);
        }
    }
}

/// ASCII-case-insensitive substring test without allocating.
trait AsciiContains {
    fn to_ascii_lowercase_contains(&self, needle: &str) -> bool;
}

impl AsciiContains for str {
    fn to_ascii_lowercase_contains(&self, needle: &str) -> bool {
        let needle = needle.as_bytes();
        self.as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    }
}

fn attr_word_eq(tag: &str, name: &str, word: &str) -> bool {
    attr_value(tag, name)
        .or_else(|| attr_value_prefix(tag, name))
        .map(|value| {
            value
                .split_ascii_whitespace()
                .any(|value| value.eq_ignore_ascii_case(word))
        })
        .unwrap_or(false)
}

fn manifest_item_is_reading_candidate(href: &str, media_type: &str, properties: &str) -> bool {
    if href.is_empty()
        || properties
            .split_ascii_whitespace()
            .any(|prop| prop == "nav")
        || media_type.eq_ignore_ascii_case("application/x-dtbncx+xml")
        || href.ends_with(".ncx")
        || href.ends_with(".css")
    {
        return false;
    }
    media_type.eq_ignore_ascii_case("application/xhtml+xml")
        || href.ends_with(".xhtml")
        || href.ends_with(".html")
}

fn ascii_starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn ascii_ends_with_ignore_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn manifest_item_is_non_reading_resource(
    href: &str,
    media_type: &str,
    properties: &str,
    is_fallback: bool,
) -> bool {
    if properties
        .split_ascii_whitespace()
        .any(|prop| prop.eq_ignore_ascii_case("nav"))
    {
        return true;
    }
    if !is_fallback
        && (ascii_starts_with_ignore_case(media_type, "image/svg")
            || media_type.eq_ignore_ascii_case("image/svg+xml")
            || ascii_ends_with_ignore_case(strip_fragment(href), ".svg"))
    {
        return false;
    }
    if ascii_starts_with_ignore_case(media_type, "image/")
        || ascii_starts_with_ignore_case(media_type, "font/")
        || ascii_starts_with_ignore_case(media_type, "audio/")
        || ascii_starts_with_ignore_case(media_type, "video/")
        || media_type.eq_ignore_ascii_case("text/css")
        || media_type.eq_ignore_ascii_case("application/x-dtbncx+xml")
        || ascii_starts_with_ignore_case(media_type, "application/font")
        || ascii_starts_with_ignore_case(media_type, "application/x-font")
        || media_type.eq_ignore_ascii_case("application/vnd.ms-opentype")
    {
        return true;
    }
    const NON_READING_EXTENSIONS: &[&str] = &[
        ".ncx", ".css", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".avif", ".bmp", ".ico",
        ".otf", ".ttf", ".woff", ".woff2", ".mp3", ".m4a", ".aac", ".ogg", ".opus", ".wav", ".mp4",
        ".webm", ".m4v",
    ];
    let href = strip_fragment(href);
    NON_READING_EXTENSIONS
        .iter()
        .any(|ext| ascii_ends_with_ignore_case(href, ext))
}

/// Judges an oversized `item` tag using only complete, quoted attributes that
/// survive in its retained prefix. An incomplete attribute cut off by the
/// tag buffer cannot reliably classify a resource (for example,
/// `media-type="image/svg+xml"` truncated to `image/` must not be treated as a
/// non-reading raster image). When no complete attribute proves the resource
/// is non-reading, the item is treated as potentially reading content.
fn overflow_item_may_be_reading(tag: &str, is_fallback: bool) -> bool {
    let value = |name: &str| attr_value(tag, name).unwrap_or("");
    !manifest_item_is_non_reading_resource(
        value("href"),
        value("media-type"),
        value("properties"),
        is_fallback,
    )
}

pub fn xhtml_text_blocks_with_css<const BLOCK_LEN: usize, const BLOCKS: usize>(
    xhtml: &str,
    css: Option<&mut CssRules<'_>>,
    output: &mut Vec<TextBlock<BLOCK_LEN>, BLOCKS>,
) -> Result<(), XhtmlError> {
    output.clear();
    struct VecSink<'a, const BLOCK_LEN: usize, const BLOCKS: usize> {
        output: &'a mut Vec<TextBlock<BLOCK_LEN>, BLOCKS>,
        continuation_open: bool,
        pending_space: bool,
    }
    impl<const BLOCK_LEN: usize, const BLOCKS: usize> XhtmlBlockSink
        for VecSink<'_, BLOCK_LEN, BLOCKS>
    {
        fn push_block(
            &mut self,
            text: &str,
            role: TextRole,
            style: FontStyle,
            align: TextAlign,
            paragraph_end: bool,
            _logical_offset: u32,
        ) -> Result<(), XhtmlError> {
            let mut rest = text;
            // Whether a space falls between the block before and the next
            // one this fragment spills into. The block before is trimmed, so
            // the space opens the next one instead.
            let mut space_before = false;
            if self.continuation_open {
                if let Some(last) = self.output.last_mut() {
                    if self.pending_space
                        && !text
                            .chars()
                            .next()
                            .map(|ch| is_html_space(ch) || is_leading_punctuation_char(ch))
                            .unwrap_or(true)
                    {
                        space_before = last.text.push(' ').is_err();
                    }
                    let used = append_text_until_full(&mut last.text, text);
                    rest = &text[used..];
                    space_before |= last.text.ends_with(' ') || rest.starts_with(is_html_space);
                    // Only the end: the block was trimmed when it was made,
                    // and a space it opens with is a split's separator.
                    while last.text.ends_with(' ') {
                        last.text.pop();
                    }
                }
            }
            // Whatever the last block had no room for, and a fragment longer
            // than one block, goes on in further blocks rather than being cut.
            let mut result = Ok(());
            while !rest.trim_matches(is_html_space).is_empty() {
                let mut owned = heapless::String::<BLOCK_LEN>::new();
                if space_before {
                    let _ = owned.push(' ');
                }
                let used = append_text_until_full(&mut owned, rest);
                if used == 0 {
                    // Not one character fits an empty block.
                    result = Err(XhtmlError::TooManyRuns);
                    break;
                }
                rest = &rest[used..];
                let space_after = owned.ends_with(' ') || rest.starts_with(is_html_space);
                if space_before {
                    while owned.len() > 1 && owned.ends_with(' ') {
                        owned.pop();
                    }
                } else {
                    trim_owned(&mut owned);
                }
                space_before = space_after;
                if owned.trim_matches(is_html_space).is_empty() {
                    continue;
                }
                result = push_owned_block(owned, role, style, align, self.output);
                if result.is_err() {
                    break;
                }
            }
            self.continuation_open = !paragraph_end;
            self.pending_space = text.chars().next_back().map(is_html_space).unwrap_or(false);
            result
        }

        fn push_text_run(
            &mut self,
            text: &str,
            role: TextRole,
            style: FontStyle,
            align: TextAlign,
            paragraph_end: bool,
            mode: TextMode,
            logical_offset: u32,
        ) -> Result<(), XhtmlError> {
            if mode != TextMode::Preformatted {
                return self.push_block(text, role, style, align, paragraph_end, logical_offset);
            }
            let mut rest = text;
            if self.continuation_open {
                if let Some(last) = self.output.last_mut() {
                    if self.pending_space && !last.text.ends_with(' ') && !rest.starts_with(' ') {
                        let _ = last.text.push(' ');
                    }
                    let used = append_literal_until_full(&mut last.text, rest);
                    rest = &rest[used..];
                }
            }
            let mut result = Ok(());
            while !rest.is_empty() {
                let mut owned = heapless::String::<BLOCK_LEN>::new();
                let used = append_literal_until_full(&mut owned, rest);
                if used == 0 {
                    result = Err(XhtmlError::TooManyRuns);
                    break;
                }
                rest = &rest[used..];
                result = push_owned_block(owned, role, style, align, self.output);
                if result.is_err() {
                    break;
                }
            }
            self.continuation_open = !paragraph_end;
            self.pending_space = false;
            result
        }
    }

    let mut sink = VecSink {
        output,
        continuation_open: false,
        pending_space: false,
    };
    xhtml_blocks_to_sink(xhtml, css, &mut sink)
}

/// The blocks of one chapter. With a rule table, a chapter that links
/// stylesheets the table does not hold stops with
/// [`XhtmlError::StylesheetsWanted`] before any block: load them and parse
/// again.
pub fn xhtml_blocks_to_sink(
    xhtml: &str,
    css: Option<&mut CssRules<'_>>,
    sink: &mut impl XhtmlBlockSink,
) -> Result<(), XhtmlError> {
    xhtml_blocks_to_sink_at(xhtml, "", css, sink)
}

/// Like [`xhtml_blocks_to_sink`], with the chapter's ZIP path for the
/// identity of its relative stylesheet links.
pub fn xhtml_blocks_to_sink_at(
    xhtml: &str,
    chapter_path: &str,
    mut css: Option<&mut CssRules<'_>>,
    sink: &mut impl XhtmlBlockSink,
) -> Result<(), XhtmlError> {
    let body_required = xhtml.contains("<body") || xhtml.contains(":body");
    let mut parser = XhtmlBlockStreamParser::new(!body_required);
    if let Some(css) = css.as_deref_mut() {
        css.begin_chapter_at(true, chapter_path);
    }
    let mut cursor = XmlCursor::new(xhtml);
    while let Some(token) = cursor.next_token() {
        if cursor.take_saw_markup_boundary() {
            parser.handle_markup_boundary();
        }
        match token {
            Token::Start(tag) => parser.handle_start(tag, css.as_deref_mut(), sink)?,
            Token::End(tag) => parser.end_event(tag, css.as_deref_mut(), sink)?,
            Token::Text(text) => parser.text_event(text, css.as_deref_mut(), sink, true)?,
            Token::Cdata(text) => parser.text_event(text, css.as_deref_mut(), sink, false)?,
        }
    }
    parser.finish(sink)
}

const SKIP_TAG_NAME_BYTES: usize = 24;

/// How many open elements at once may each change the style of their text
/// through a stylesheet or a `style` attribute. One nested deeper than that
/// keeps the style around it.
const ELEMENT_FRAMES: usize = 8;

/// What a styled element put aside when it opened, to put back when it
/// closes.
#[derive(Clone, Copy)]
struct ElementFrame {
    /// The element's depth among the open elements.
    depth: u16,
    italic_depth: u8,
    bold_depth: u8,
    inherited_align: Option<TextAlign>,
    white_space: Option<CssWhiteSpace>,
    unindented: bool,
    visibility_hidden: bool,
    /// The element's own closing margin, not restored from the outer frame.
    scene_end: SceneEnd,
}

impl ElementFrame {
    const EMPTY: Self = Self {
        depth: 0,
        italic_depth: 0,
        bold_depth: 0,
        inherited_align: None,
        white_space: None,
        unindented: false,
        visibility_hidden: false,
        scene_end: SceneEnd::None,
    };
}

/// Whether closing a paragraph can mark a scene boundary. Both large
/// margins mark an inset only once the element actually contains content.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SceneEnd {
    #[default]
    None,
    After,
    EmptyInset,
}

/// What a block element's style says of the block itself. These properties
/// are read on block elements only. On an inline element they would change
/// part of a paragraph, which has one alignment and one indent.
#[derive(Clone, Copy, Default)]
struct BlockStyle {
    align: Option<TextAlign>,
    white_space: Option<CssWhiteSpace>,
    unindented: Option<bool>,
    scene_end: SceneEnd,
}

/// Resumable form of the XHTML block state machine: the one extraction
/// path behind both [`xhtml_blocks_to_sink`] (whole document in RAM) and
/// the streamed front-end on [`StreamingXmlTokenizer`], which lets
/// firmware decode spine members of any size through a bounded window.
pub struct XhtmlBlockStreamParser {
    block: heapless::String<384>,
    role: TextRole,
    align: TextAlign,
    bold_depth: u8,
    italic_depth: u8,
    in_body: bool,
    skip_depth: u8,
    skip_tag: Option<heapless::String<SKIP_TAG_NAME_BYTES>>,
    list_kind_stack: [ListKind; 8],
    list_count_stack: [u16; 8],
    list_depth: usize,
    li_depth: u8,
    /// Bytes of this spine item's logical content stream already emitted.
    /// Reset by construction, and a parser is built per spine item, so an
    /// offset is always relative to the item a stored anchor names.
    stream_offset: u32,
    /// Inside an `<svg>` whose image the sink wants and has not had yet.
    svg_image_pending: bool,
    /// Open elements nested inside the pending `<svg>`.
    svg_depth: u16,
    /// Depth inside `<svg>` where a `display: none` or `hidden` subtree began, or 0.
    svg_hidden_depth: u16,
    /// Bitmask of effective `visibility: hidden` per `<svg>` depth (bit 0 = `<svg>`).
    svg_vis_mask: u32,
    /// The open block's start tag floats it left: an image in it goes to
    /// [`XhtmlBlockSink::push_floated_image`].
    float_left_block: bool,
    /// Open elements of the body that are not skipped.
    element_depth: u16,
    frames: [ElementFrame; ELEMENT_FRAMES],
    frame_count: u8,
    /// The alignment an open element set, which a block inside it takes
    /// when it sets none of its own, as `text-align` inherits.
    inherited_align: Option<TextAlign>,
    /// The `white-space` an open block element set. Without one, text is
    /// preformatted inside `<pre>` and not elsewhere.
    css_white_space: Option<CssWhiteSpace>,
    /// An open block element set `text-indent` to nothing.
    unindented: bool,
    /// Text and inline content are hidden by inherited `visibility: hidden`.
    visibility_hidden: bool,
    /// Body text has come since the chapter's start, its last heading or
    /// its last scene break. A break with none before it separates nothing.
    text_since_break: bool,
    /// A paragraph has opened or closed since the last text, so the next
    /// text settles whether a scene break goes before it.
    margins_changed: bool,
    /// A paragraph opened since the last text has a scene's top margin.
    opened_scene_before: bool,
    /// A paragraph opened since the last text has a scene's bottom margin.
    opened_scene_after: bool,
    /// A paragraph closed since the last text had a scene's bottom margin.
    closed_scene_after: bool,
    /// The last paragraph with text had a scene's top margin.
    scene_margin_before: bool,
    /// Inside the skipped `<head>`, where stylesheet links and `<style>`
    /// elements are read.
    in_head: bool,
    /// Inside a `<style>` of the head: its text is a stylesheet.
    in_style: bool,
    /// Open `<sup>` elements: digits inside take their superscript forms.
    sup_depth: u8,
    /// Open `<pre>` elements: text inside keeps its line breaks and spacing.
    pre_depth: u8,
    /// The preformatted line in hand holds something other than spacing.
    pre_line_open: bool,
    /// Leading preformatted spaces buffered before any non-space character
    /// or line break confirms the line.
    pre_leading_spaces: u16,
    /// Immediately inside an opening `<pre>` tag where the first newline is
    /// discarded per HTML parsing rules.
    pre_strip_leading_newline: bool,
    /// The last preformatted character was a carriage return, whose line
    /// feed is the same line break.
    pre_after_cr: bool,
    /// The last preformatted character emitted was a space (`' '` or NBSP),
    /// carried across inline style runs so consecutive spaces stay separate.
    pre_after_space: bool,
    /// The open paragraph has already emitted text or an inline image.
    paragraph_open: bool,
    /// Tracks whether the open non-preformatted paragraph holds only `'*'` and
    /// whitespace (`1..=3` stars, or `0xFF` once ruled out) so a standalone
    /// decorative separator can clear surrounding margins.
    para_stars: u8,
    /// Style runs deferred while `para_stars` is still unsettled: byte end
    /// offsets into `block` packed with their [`FontStyle`].
    deferred_star_runs: [u16; DEFERRED_STAR_RUNS],
    deferred_star_runs_len: u8,
}

const NO_BREAK_SPACE: char = '\u{00A0}';
const PARA_STARS_COUNT_MASK: u8 = 0x03;
const PARA_STARS_SETTLED: u8 = 0x04;
const PARA_STARS_NONE: u8 = 0xFF;
const DEFERRED_STAR_RUNS: usize = 8;

fn pack_star_run(end: usize, style: FontStyle) -> u16 {
    let style_bits = match style {
        FontStyle::Regular => 0u16,
        FontStyle::Italic => 1,
        FontStyle::Bold => 2,
        FontStyle::BoldItalic => 3,
    };
    ((end as u16) & 0x0FFF) | (style_bits << 12)
}

fn unpack_star_run(packed: u16) -> (usize, FontStyle) {
    let end = usize::from(packed & 0x0FFF);
    let style = match (packed >> 12) & 0x03 {
        1 => FontStyle::Italic,
        2 => FontStyle::Bold,
        3 => FontStyle::BoldItalic,
        _ => FontStyle::Regular,
    };
    (end, style)
}

/// The superscript form of an ASCII digit; anything else as it is.
fn superscript_digit(ch: char) -> char {
    match ch {
        '0' => '\u{2070}',
        '1' => '\u{00B9}',
        '2' => '\u{00B2}',
        '3' => '\u{00B3}',
        '4' => '\u{2074}',
        '5' => '\u{2075}',
        '6' => '\u{2076}',
        '7' => '\u{2077}',
        '8' => '\u{2078}',
        '9' => '\u{2079}',
        other => other,
    }
}

/// Returns the next decoded or raw character from `rest` and the byte count to advance.
/// When `decode_entities` is true, HTML entities like `&amp;` or `&#x2014;` are decoded
/// and the advance encompasses the entity including its trailing semicolon if present.
fn next_text_char(rest: &str, decode_entities: bool) -> Option<(char, usize)> {
    if decode_entities {
        if let Some(decoded) = decode_html_entity(rest) {
            return Some((decoded, rest.find(';').map_or(1, |index| index + 1)));
        }
    }
    let ch = rest.chars().next()?;
    Some((ch, ch.len_utf8()))
}

/// Decodes attribute entities while preserving exact typographic space
/// codepoints (`U+2002`, `U+2003`, `U+2009`) rather than folding them to `' '`.
pub(super) fn next_attr_char(rest: &str) -> Option<(char, usize)> {
    if rest.starts_with("&ensp;") {
        return Some(('\u{2002}', "&ensp;".len()));
    }
    if rest.starts_with("&emsp;") {
        return Some(('\u{2003}', "&emsp;".len()));
    }
    if rest.starts_with("&thinsp;") {
        return Some(('\u{2009}', "&thinsp;".len()));
    }
    next_text_char(rest, true)
}

/// Decodes entities in CSS input (`style="..."` or `<style>...</style>`)
/// while preserving typographic space characters (`&nbsp;`, `&ensp;`, `&emsp;`,
/// `&thinsp;`) as non-CSS-whitespace codepoints.
fn next_css_char(rest: &str) -> Option<(char, usize)> {
    if rest.starts_with("&nbsp;") {
        return Some(('\u{00A0}', "&nbsp;".len()));
    }
    next_attr_char(rest)
}

impl XhtmlBlockStreamParser {
    /// `assume_in_body` mirrors the whole-document behavior for inputs
    /// without a `<body>` element: callers that cannot scan ahead decide
    /// from whatever prefix they have.
    pub fn new(assume_in_body: bool) -> Self {
        Self {
            block: heapless::String::new(),
            role: TextRole::Body,
            align: TextAlign::Justify,
            bold_depth: 0,
            italic_depth: 0,
            in_body: assume_in_body,
            skip_depth: 0,
            skip_tag: None,
            list_kind_stack: [ListKind::Unordered; 8],
            list_count_stack: [0u16; 8],
            list_depth: 0,
            li_depth: 0,
            stream_offset: 0,
            svg_image_pending: false,
            svg_depth: 0,
            svg_hidden_depth: 0,
            svg_vis_mask: 0,
            float_left_block: false,
            element_depth: 0,
            frames: [ElementFrame::EMPTY; ELEMENT_FRAMES],
            frame_count: 0,
            inherited_align: None,
            css_white_space: None,
            unindented: false,
            visibility_hidden: false,
            text_since_break: false,
            margins_changed: false,
            opened_scene_before: false,
            opened_scene_after: false,
            closed_scene_after: false,
            scene_margin_before: false,
            in_head: false,
            in_style: false,
            sup_depth: 0,
            pre_depth: 0,
            pre_line_open: false,
            pre_leading_spaces: 0,
            pre_strip_leading_newline: false,
            pre_after_cr: false,
            pre_after_space: false,
            paragraph_open: false,
            para_stars: 0,
            deferred_star_runs: [0; DEFERRED_STAR_RUNS],
            deferred_star_runs_len: 0,
        }
    }

    /// Bytes of the logical content stream emitted so far, which is where the
    /// next block will start. Exposed for tests that check the coordinate
    /// space directly rather than through a sink.
    pub fn stream_offset(&self) -> u32 {
        self.stream_offset
    }

    /// A text or CDATA event from the tokenizer: a stylesheet when it is
    /// inside a `<style>` of the head, and the chapter's text otherwise.
    pub fn text_event(
        &mut self,
        text: &str,
        css: Option<&mut CssRules<'_>>,
        sink: &mut impl XhtmlBlockSink,
        decode_entities: bool,
    ) -> Result<(), XhtmlError> {
        if self.in_style {
            match css {
                Some(css) if decode_entities => feed_style_text(css, text),
                Some(css) => css.feed(text.as_bytes()),
                None => {}
            }
            return Ok(());
        }
        if decode_entities {
            self.handle_text(text, sink)
        } else {
            self.handle_cdata(text, sink)
        }
    }

    /// An end tag from the tokenizer.
    pub fn end_event(
        &mut self,
        tag: &str,
        css: Option<&mut CssRules<'_>>,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        if self.in_style && tag_name_is(tag, "style") {
            self.in_style = false;
            if let Some(css) = css {
                css.end_sheet();
            }
        }
        self.handle_end(tag, sink)
    }

    /// A start tag inside the skipped `<head>`.
    #[inline(never)]
    fn head_start(&mut self, tag: &str, css: Option<&mut CssRules<'_>>) {
        let Some(css) = css else {
            return;
        };
        let is_style = tag_name_is(tag, "style");
        if has_attribute(tag, "disabled") {
            if is_style {
                self.in_style = false;
            }
            return;
        }
        let mut buf = heapless::String::<256>::new();
        if tag_name_is(tag, "link") {
            let Some(raw_rel) = attr_value(tag, "rel") else {
                return;
            };
            if !decode_attr_into(raw_rel, &mut buf) {
                return;
            }
            let has = |word: &str| {
                buf.as_str()
                    .split_ascii_whitespace()
                    .any(|found| found.eq_ignore_ascii_case(word))
            };
            // An alternate stylesheet is one the reader would have to pick.
            if !has("stylesheet") || has("alternate") {
                return;
            }
            if let Some(raw_type) = attr_value(tag, "type") {
                if !decode_attr_into(raw_type, &mut buf) || !css_type_applies(Some(buf.as_str())) {
                    return;
                }
            }
            if let Some(raw_media) = attr_value(tag, "media") {
                if !decode_attr_into(raw_media, &mut buf) || !media_applies(Some(buf.as_str())) {
                    return;
                }
            }
            // Keep `href` raw: callers resolve it through `resolve_image_path`,
            // which decodes XML entities once (matching `<img src>`).
            css.link(attr_value(tag, "href").unwrap_or(""));
        } else if is_style && !tag.trim_end().ends_with('/') {
            let type_ok = match attr_value(tag, "type") {
                Some(raw_type) => {
                    decode_attr_into(raw_type, &mut buf) && css_type_applies(Some(buf.as_str()))
                }
                None => true,
            };
            let media_ok = match attr_value(tag, "media") {
                Some(raw_media) => {
                    decode_attr_into(raw_media, &mut buf) && media_applies(Some(buf.as_str()))
                }
                None => true,
            };
            self.in_style = type_ok && media_ok;
        }
    }

    pub fn handle_start(
        &mut self,
        tag: &str,
        css: Option<&mut CssRules<'_>>,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        self.handle_start_tag(tag, false, false, css, sink)
    }

    fn handle_start_tag(
        &mut self,
        tag: &str,
        force_self_closing: bool,
        from_overflow: bool,
        mut css: Option<&mut CssRules<'_>>,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        self.pre_after_cr = false;
        let self_closing = force_self_closing || tag.trim_end().ends_with('/');
        if self.skip_depth > 0 {
            if self.in_head && !from_overflow {
                self.head_start(tag, css.as_deref_mut());
            }
            if self.svg_image_pending {
                let elem_style = element_style_for(tag, css.as_deref(), from_overflow);
                let elem_disp_hidden = elem_style.display_none() || tag_is_hidden_by_attribute(tag);
                let parent_vis = (self.svg_vis_mask >> self.svg_depth.min(31)) & 1 != 0;
                let elem_vis = elem_style.visibility().unwrap_or(parent_vis);
                if !from_overflow
                    && tag_name_is(tag, "image")
                    && self.svg_hidden_depth == 0
                    && !elem_disp_hidden
                    && !elem_vis
                {
                    if let Some(href) = svg_image_href(tag) {
                        self.svg_image_pending = false;
                        self.flush(sink)?;
                        let pending_break = self.pending_scene_break();
                        let taken = sink.push_svg_image(href, self.stream_offset, pending_break)?;
                        self.stream_offset = self.stream_offset.saturating_add(taken);
                        if taken > 0 {
                            self.finish_image_margins(pending_break);
                        }
                    }
                }
                if self.svg_image_pending && !self_closing && !tag_is_void(tag) {
                    let next_depth = self
                        .svg_depth
                        .checked_add(1)
                        .ok_or(XhtmlError::NestingTooDeep)?;
                    if next_depth >= 32 && elem_vis != parent_vis {
                        return Err(XhtmlError::NestingTooDeep);
                    }
                    self.svg_depth = next_depth;
                    if self.svg_hidden_depth == 0 && elem_disp_hidden {
                        self.svg_hidden_depth = next_depth;
                    }
                    if next_depth < 32 {
                        if elem_vis {
                            self.svg_vis_mask |= 1 << next_depth;
                        } else {
                            self.svg_vis_mask &= !(1 << next_depth);
                        }
                    }
                }
            }
            // Only a matching close ends this skipped subtree. Nested
            // elements with the same name need their own matching closes;
            // empty elements do not contribute to the outstanding depth.
            if self.skip_tag_matches(tag) && !self_closing && !tag_is_void(tag) {
                self.skip_depth = self
                    .skip_depth
                    .checked_add(1)
                    .ok_or(XhtmlError::NestingTooDeep)?;
            }
            return Ok(());
        }
        if tag_name_is(tag, "body") {
            if let Some(css) = css.as_deref_mut().filter(|_| !self_closing) {
                // Nothing pushed yet means the caller can still start over.
                if !css.begin_body(self.stream_offset == 0) {
                    return Err(XhtmlError::StylesheetsWanted);
                }
            }
            self.in_body = !self_closing;
            if self.in_body {
                // Only resolve linked rules after the restart check. The
                // body is the inheritance root and needs no element frame.
                let style = element_style_for(tag, css.as_deref(), from_overflow);
                self.in_body = !style.display_none() && !tag_is_hidden_by_attribute(tag);
                let own = self.block_style(tag, style);
                self.italic_depth = u8::from(style.italic() == Some(true));
                self.bold_depth = u8::from(style.bold() == Some(true));
                self.inherited_align = own.align;
                self.align = own.align.unwrap_or(TextAlign::Justify);
                self.css_white_space = own.white_space;
                self.unindented = own.unindented.unwrap_or(false);
                self.visibility_hidden = style.visibility() == Some(true);
            }
            return Ok(());
        }
        // Inside the body an element's style is its stylesheet rules with
        // its `style` attribute over them. `display: none` and hidden
        // attributes skip the subtree; `visibility: hidden` inherits and can
        // be restored by a descendant with `visibility: visible`. Any nested
        // start tag ends the `<pre>` opening boundary before content arrives.
        self.pre_strip_leading_newline = false;
        let style = if self.in_body {
            element_style_for(tag, css.as_deref(), from_overflow)
        } else {
            CssStyle::default()
        };
        let hidden = if self.in_body {
            style.display_none() || tag_is_hidden_by_attribute(tag)
        } else {
            tag_is_hidden(tag)
        };
        let elem_vis_hidden = style.visibility().unwrap_or(self.visibility_hidden);
        if self.skip_depth == 0
            && (tag_name_is(tag, "head")
                || tag_name_is(tag, "style")
                || tag_name_is(tag, "script")
                || tag_name_is(tag, "svg")
                || tag_name_is(tag, "nav")
                || hidden
                || tag_is_pagebreak(tag))
        {
            if !self_closing && !tag_is_void(tag) {
                self.skip_tag = tag_local_name(tag).map(bounded_skip_name);
                self.skip_depth = self.skip_depth.saturating_add(1);
                self.in_head = tag_name_is(tag, "head");
                self.svg_image_pending =
                    !hidden && self.in_body && tag_name_is(tag, "svg") && sink.wants_svg_images();
                if self.svg_image_pending {
                    self.svg_depth = 0;
                    self.svg_hidden_depth = 0;
                    self.svg_vis_mask = u32::from(elem_vis_hidden);
                }
            }
            return Ok(());
        }
        if !self.in_body || self.skip_depth > 0 {
            return Ok(());
        }
        let can_frame = self_closing || usize::from(self.frame_count) < self.frames.len();
        if !can_frame && !tag_is_void(tag) && elem_vis_hidden != self.visibility_hidden {
            return Err(XhtmlError::NestingTooDeep);
        }
        let mut own = BlockStyle::default();
        let prev_role = self.role;
        let prev_align = self.align;
        let prev_bold_depth = self.bold_depth;
        let prev_italic_depth = self.italic_depth;
        let prev_list_depth = self.list_depth;
        let prev_li_depth = self.li_depth;
        let prev_sup_depth = self.sup_depth;
        let prev_pre_depth = self.pre_depth;
        if tag_name_is(tag, "table") {
            self.flush(sink)?;
            own = self.block_style(tag, style);
            own.align = if can_frame {
                table_align_for_tag(tag, style)
            } else {
                None
            };
            self.align = own
                .align
                .or(self.inherited_align)
                .unwrap_or(TextAlign::Justify);
        } else if tag_name_is(tag, "td") || tag_name_is(tag, "th") {
            if !elem_vis_hidden {
                append_table_cell_separator(&mut self.block);
            }
        } else if tag_name_is(tag, "br") {
            if !elem_vis_hidden && self.white_space() != CssWhiteSpace::Normal {
                self.end_pre_line(sink)?;
            } else {
                self.flush(sink)?;
            }
        } else if tag_name_is(tag, "hr") {
            self.flush(sink)?;
            if !elem_vis_hidden {
                self.push_scene_break(sink)?;
            }
        } else if tag_name_is(tag, "img") {
            if !from_overflow && !elem_vis_hidden {
                let (src, alt) = (attr_value(tag, "src").unwrap_or(""), attr_value(tag, "alt"));
                if sink.wants_inline_images() {
                    self.push_inline_image(src, alt, sink)?;
                } else if self.white_space() != CssWhiteSpace::Normal
                    && !sink.non_inline_image_visible(src, alt)
                {
                    // An invisible placeholder in preformatted text does not end the
                    // open line, clear deferred indentation, or emit a blank paragraph.
                } else {
                    self.flush(sink)?;
                    let pending_break = self.pending_scene_break();
                    let (taken, visible) = sink.push_image_with_break(
                        src,
                        alt,
                        false,
                        self.stream_offset,
                        pending_break,
                        None,
                    )?;
                    self.stream_offset = self.stream_offset.saturating_add(taken);
                    if visible && taken > 0 {
                        self.finish_image_margins(pending_break);
                    }
                }
            }
        } else if tag_name_is(tag, "ul") || tag_name_is(tag, "ol") {
            self.flush(sink)?;
            if self.list_depth < self.list_kind_stack.len() {
                self.list_kind_stack[self.list_depth] = if tag_name_is(tag, "ol") {
                    ListKind::Ordered
                } else {
                    ListKind::Unordered
                };
                self.list_count_stack[self.list_depth] = 0;
                self.list_depth += 1;
            }
        } else if tag_starts_block(tag) || (tag_is_figure(tag) && sink.wants_inline_images()) {
            if tag_name_is(tag, "li") {
                self.flush(sink)?;
                self.li_depth = self.li_depth.saturating_add(1);
                append_list_marker(
                    &mut self.block,
                    &mut self.list_count_stack,
                    &self.list_kind_stack,
                    self.list_depth,
                    !elem_vis_hidden,
                );
            } else if !(self.li_depth > 0 && self.block_holds_only_list_marker()) {
                self.flush(sink)?;
            }
            // Only a sink that keeps images in their lines asks.
            self.float_left_block = sink.wants_inline_images() && tag_floats_left(tag);
            own = self.block_style(tag, style);
            if !can_frame {
                own.align = None;
            }
            self.align = own
                .align
                .or(self.inherited_align)
                .unwrap_or(TextAlign::Justify);
            if tag_name_is(tag, "pre") {
                self.pre_depth = self
                    .pre_depth
                    .checked_add(1)
                    .ok_or(XhtmlError::NestingTooDeep)?;
                self.pre_strip_leading_newline = true;
                self.pre_after_cr = false;
                self.pre_after_space = false;
                own.white_space = own.white_space.or(Some(CssWhiteSpace::Pre));
            }
            if can_frame
                && !elem_vis_hidden
                && (tag_name_is(tag, "p") || tag_name_is(tag, "div") || tag_name_is(tag, "section"))
            {
                own.scene_end = self.open_paragraph_margins(style);
            }
        } else if tag_name_is(tag, "h1") {
            self.flush(sink)?;
            self.role = TextRole::Heading1;
            self.align = TextAlign::Center;
            self.bold_depth = self.bold_depth.saturating_add(1);
            own.white_space = style.white_space();
        } else if tag_name_is(tag, "h2") {
            self.flush(sink)?;
            self.role = TextRole::Heading2;
            self.align = TextAlign::Center;
            self.bold_depth = self.bold_depth.saturating_add(1);
            own.white_space = style.white_space();
        } else if tag_name_is(tag, "h3")
            || tag_name_is(tag, "h4")
            || tag_name_is(tag, "h5")
            || tag_name_is(tag, "h6")
        {
            self.flush(sink)?;
            self.role = TextRole::Heading3;
            self.align = TextAlign::Center;
            self.bold_depth = self.bold_depth.saturating_add(1);
            own.white_space = style.white_space();
        } else if tag_name_is(tag, "blockquote") {
            self.flush(sink)?;
            self.role = TextRole::BlockQuote;
            own = self.block_style(tag, style);
            if !can_frame {
                own.align = None;
            }
            self.align = own
                .align
                .or(self.inherited_align)
                .unwrap_or(TextAlign::Left);
            self.italic_depth = self.italic_depth.saturating_add(1);
        } else if tag_name_is(tag, "strong") || tag_name_is(tag, "b") {
            self.flush_continue(sink)?;
            self.bold_depth = self.bold_depth.saturating_add(1);
        } else if tag_is_italic(tag) {
            self.flush_continue(sink)?;
            self.italic_depth = self.italic_depth.saturating_add(1);
        } else if tag_name_is(tag, "sup") {
            self.sup_depth = self
                .sup_depth
                .checked_add(1)
                .ok_or(XhtmlError::NestingTooDeep)?;
        }
        // XML empty elements have both an opening and a closing effect.
        // Hidden/void skips returned above without opening any state, while
        // formatting, list, table and block starts here must be balanced.
        // A self-closing element's scope ends immediately, so enclosing
        // container state (role, alignment, table and list nesting, and inline
        // style depths) must not be discarded or underflow when synthetic
        // close runs.
        if self_closing {
            self.close_tag(tag, sink)?;
            self.close_scene_end(own.scene_end);
            self.list_depth = prev_list_depth;
            self.li_depth = prev_li_depth;
            self.sup_depth = prev_sup_depth;
            self.pre_depth = prev_pre_depth;
            self.bold_depth = prev_bold_depth;
            self.italic_depth = prev_italic_depth;
            self.role = prev_role;
            self.align = prev_align;
        } else if !tag_is_void(tag) {
            let heading = self.role != prev_role && self.in_heading();
            if heading && !elem_vis_hidden {
                // A heading starts its own part of the chapter.
                self.forget_margins();
            }
            let saved = ElementFrame {
                depth: 0,
                italic_depth: prev_italic_depth,
                bold_depth: prev_bold_depth,
                inherited_align: self.inherited_align,
                white_space: self.css_white_space,
                unindented: self.unindented,
                visibility_hidden: self.visibility_hidden,
                scene_end: own.scene_end,
            };
            self.open_element(style, heading, tag_name_is(tag, "pre"), own, saved, sink)?;
        }
        Ok(())
    }

    fn in_heading(&self) -> bool {
        !matches!(self.role, TextRole::Body | TextRole::BlockQuote)
    }

    /// How text is spaced here. An open block element's `white-space` says,
    /// and without one text is preformatted inside `<pre>`.
    fn white_space(&self) -> CssWhiteSpace {
        self.css_white_space.unwrap_or(if self.pre_depth > 0 {
            CssWhiteSpace::Pre
        } else {
            CssWhiteSpace::Normal
        })
    }

    /// What `style` says of the block element `tag` opens.
    fn block_style(&self, tag: &str, style: CssStyle) -> BlockStyle {
        // A paragraph the book sets apart by the space around it keeps the
        // indent, which sets paragraphs apart here.
        let spaced = style.margin_before() == Some(CssMargin::Paragraph)
            || style.margin_after() == Some(CssMargin::Paragraph);
        BlockStyle {
            align: block_align_for_tag(tag, style),
            white_space: style.white_space(),
            unindented: style
                .unindented()
                .filter(|unindented| !unindented || !spaced),
            scene_end: SceneEnd::None,
        }
    }

    /// Notes the margins of a paragraph that opens, for the next text to
    /// settle, and returns whether its bottom margin is a scene's. A
    /// centered paragraph is taken for an ornament that marks the break
    /// itself. One with a scene's margin on both sides and text inside is
    /// set apart from the text around it, as a letter is, and breaks no
    /// scene.
    fn open_paragraph_margins(&mut self, style: CssStyle) -> SceneEnd {
        let centered = self.align == TextAlign::Center;
        let before = !centered && style.margin_before() == Some(CssMargin::Scene);
        let after = !centered && style.margin_after() == Some(CssMargin::Scene);
        self.margins_changed = true;
        if before && after {
            // Delay both margins until the close, unless text or a picture
            // settles them first and identifies this as an inset.
            return SceneEnd::EmptyInset;
        }
        self.opened_scene_before |= before;
        self.opened_scene_after |= after;
        if after {
            SceneEnd::After
        } else {
            SceneEnd::None
        }
    }

    fn close_scene_end(&mut self, scene_end: SceneEnd) {
        match scene_end {
            SceneEnd::EmptyInset => {
                self.scene_margin_before = false;
                self.opened_scene_before = true;
                self.margins_changed = true;
            }
            SceneEnd::After => {
                self.closed_scene_after = true;
                self.margins_changed = true;
            }
            SceneEnd::None => {}
        }
    }

    /// A pending inset that encounters content no longer marks a break.
    fn settle_insets(&mut self) {
        for frame in self.frames.iter_mut().take(usize::from(self.frame_count)) {
            if frame.scene_end == SceneEnd::EmptyInset {
                frame.scene_end = SceneEnd::None;
            }
        }
    }

    fn pending_scene_break(&self) -> bool {
        self.margins_changed
            && ((self.opened_scene_before && !self.scene_margin_before)
                || (self.closed_scene_after && !self.opened_scene_after))
            && self.text_since_break
            && !self.in_heading()
    }

    /// Settles, at the first text or picture after a paragraph opened or
    /// closed, whether a scene break goes before it. A margin is a scene's
    /// only next to a paragraph without it. One that every paragraph has is
    /// how the book spaces its paragraphs.
    #[inline(never)]
    fn settle_margins(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        self.settle_insets();
        let before = core::mem::take(&mut self.opened_scene_before);
        let after = core::mem::take(&mut self.opened_scene_after);
        let closed_after = core::mem::take(&mut self.closed_scene_after);
        let wanted = (before && !self.scene_margin_before) || (closed_after && !after);
        self.margins_changed = false;
        self.scene_margin_before = before;
        if wanted && self.text_since_break && !self.in_heading() {
            self.push_scene_break(sink)?;
        }
        Ok(())
    }

    /// Drops the margins noted so far, where a heading or a rule already
    /// separates what follows.
    fn forget_margins(&mut self) {
        self.settle_insets();
        self.text_since_break = false;
        self.margins_changed = false;
        self.opened_scene_before = false;
        self.opened_scene_after = false;
        self.closed_scene_after = false;
    }

    /// Updates scene-margin state after an image that contributed visible content.
    fn finish_image_margins(&mut self, pending_break: bool) {
        if pending_break {
            let before = self.opened_scene_before;
            self.forget_margins();
            self.scene_margin_before = before;
        } else if self.margins_changed {
            self.settle_insets();
            let before = core::mem::take(&mut self.opened_scene_before);
            self.opened_scene_after = false;
            self.closed_scene_after = false;
            self.margins_changed = false;
            self.scene_margin_before = before;
        }
        if !self.in_heading() {
            self.text_since_break = true;
        }
    }

    /// A scene break as a line of its own.
    fn push_scene_break(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        self.forget_margins();
        push_block_at(
            sink,
            &mut self.stream_offset,
            "* * *",
            TextRole::Body,
            FontStyle::Regular,
            TextAlign::Center,
            true,
        )
    }

    /// Called before a character that is not spacing joins the open block.
    #[inline]
    fn before_text(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        self.paragraph_open = true;
        if self.margins_changed {
            self.settle_margins(sink)?;
        }
        if !self.text_since_break {
            self.text_since_break = !self.in_heading();
        }
        Ok(())
    }

    /// Counts an element that stays open, and applies what its style says
    /// of its text. `saved` is the state from before its tag took effect.
    fn open_element(
        &mut self,
        style: CssStyle,
        heading: bool,
        is_pre: bool,
        own: BlockStyle,
        saved: ElementFrame,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        self.element_depth = self
            .element_depth
            .checked_add(1)
            .ok_or(XhtmlError::NestingTooDeep)?;
        let italic = style
            .italic()
            .filter(|&wanted| wanted != (self.italic_depth > 0));
        // A heading keeps the reader's own weight.
        let bold = style
            .bold()
            .filter(|&wanted| (wanted || !heading) && wanted != (self.bold_depth > 0));
        let white_space = own
            .white_space
            .filter(|wanted| *wanted != self.white_space());
        let unindented = own.unindented.filter(|wanted| *wanted != self.unindented);
        let vis_change = style
            .visibility()
            .filter(|&hidden| hidden != self.visibility_hidden);
        if italic.is_none()
            && bold.is_none()
            && own.align.is_none()
            && white_space.is_none()
            && unindented.is_none()
            && vis_change.is_none()
            && own.scene_end == SceneEnd::None
        {
            return Ok(());
        }
        let Some(frame) = self.frames.get_mut(usize::from(self.frame_count)) else {
            if vis_change.is_some() {
                return Err(XhtmlError::NestingTooDeep);
            }
            return Ok(());
        };
        *frame = ElementFrame {
            depth: self.element_depth,
            ..saved
        };
        self.frame_count += 1;
        let depth_for = |wanted: Option<bool>, depth: u8| match wanted {
            Some(true) => depth.max(1),
            Some(false) => 0,
            None => depth,
        };
        let italic_depth = depth_for(italic, self.italic_depth);
        let bold_depth = depth_for(bold, self.bold_depth);
        self.set_style_depths(italic_depth, bold_depth, sink)?;
        if own.align.is_some() {
            self.inherited_align = own.align;
        }
        if white_space.is_some() {
            self.css_white_space = white_space;
            self.pre_strip_leading_newline = is_pre && white_space != Some(CssWhiteSpace::Normal);
            self.pre_after_cr = false;
            self.pre_after_space = false;
            if white_space != Some(CssWhiteSpace::Pre) {
                self.pre_leading_spaces = 0;
            }
        }
        if let Some(unindented) = unindented {
            self.unindented = unindented;
        }
        if let Some(vis_hidden) = vis_change {
            self.visibility_hidden = vis_hidden;
        }
        Ok(())
    }

    /// Ends the run in hand when the text after it is styled otherwise.
    fn set_style_depths(
        &mut self,
        italic_depth: u8,
        bold_depth: u8,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        if style_for(bold_depth, italic_depth) != style_for(self.bold_depth, self.italic_depth) {
            self.flush_continue(sink)?;
        }
        self.italic_depth = italic_depth;
        self.bold_depth = bold_depth;
        Ok(())
    }

    /// Uncounts an element at its end tag and puts back what it, or an
    /// element left open inside it, put aside.
    fn close_element(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        while let Some(frame) = usize::from(self.frame_count)
            .checked_sub(1)
            .and_then(|top| self.frames.get(top).copied())
        {
            if frame.depth < self.element_depth {
                break;
            }
            self.frame_count -= 1;
            self.set_style_depths(frame.italic_depth, frame.bold_depth, sink)?;
            if self.inherited_align != frame.inherited_align {
                self.inherited_align = frame.inherited_align;
                self.align = self.inherited_align.unwrap_or(TextAlign::Justify);
            }
            if self.css_white_space != frame.white_space {
                self.pre_strip_leading_newline = false;
                self.pre_after_space = false;
            }
            self.css_white_space = frame.white_space;
            self.unindented = frame.unindented;
            self.visibility_hidden = frame.visibility_hidden;
            if frame.depth == self.element_depth {
                self.close_scene_end(frame.scene_end);
            }
        }
        self.element_depth = self.element_depth.saturating_sub(1);
        Ok(())
    }

    pub fn handle_end(
        &mut self,
        tag: &str,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        self.pre_after_cr = false;
        if self.close_tag(tag, sink)? && !tag_is_void(tag) {
            self.close_element(sink)?;
        }
        Ok(())
    }

    /// What an end tag does by its name. `false` when it closes no counted
    /// element: the body, a skipped subtree, or anything outside the body.
    fn close_tag(&mut self, tag: &str, sink: &mut impl XhtmlBlockSink) -> Result<bool, XhtmlError> {
        if tag_name_is(tag, "body") {
            self.flush(sink)?;
            self.in_body = false;
            return Ok(false);
        }
        if self.skip_tag_matches(tag) {
            self.skip_depth = self.skip_depth.saturating_sub(1);
            if self.skip_depth == 0 {
                self.skip_tag = None;
                self.svg_image_pending = false;
                self.svg_depth = 0;
                self.svg_hidden_depth = 0;
                self.svg_vis_mask = 0;
                self.in_head = false;
                self.in_style = false;
                return Ok(false);
            }
        }
        if !self.in_body || self.skip_depth > 0 {
            if self.skip_depth > 0
                && self.svg_image_pending
                && !tag_is_void(tag)
                && self.svg_depth > 0
            {
                if self.svg_hidden_depth == self.svg_depth {
                    self.svg_hidden_depth = 0;
                }
                self.svg_depth -= 1;
            }
            return Ok(false);
        }
        if tag_name_is(tag, "table") {
            self.flush(sink)?;
        } else if tag_name_is(tag, "ul") || tag_name_is(tag, "ol") {
            self.flush(sink)?;
            self.list_depth = self.list_depth.saturating_sub(1);
        } else if tag_name_is(tag, "h1")
            || tag_name_is(tag, "h2")
            || tag_name_is(tag, "h3")
            || tag_name_is(tag, "h4")
            || tag_name_is(tag, "h5")
            || tag_name_is(tag, "h6")
        {
            if self.white_space() == CssWhiteSpace::Pre && !self.pre_line_open {
                self.block.clear();
                self.pre_leading_spaces = 0;
                self.deferred_star_runs_len = 0;
            }
            self.flush(sink)?;
            self.role = TextRole::Body;
            self.bold_depth = self.bold_depth.saturating_sub(1);
            self.align = self.inherited_align.unwrap_or(TextAlign::Justify);
        } else if tag_name_is(tag, "blockquote") {
            self.flush(sink)?;
            self.role = TextRole::Body;
            self.italic_depth = self.italic_depth.saturating_sub(1);
            self.align = self.inherited_align.unwrap_or(TextAlign::Justify);
        } else if tag_name_is(tag, "strong") || tag_name_is(tag, "b") {
            self.flush_continue(sink)?;
            self.bold_depth = self.bold_depth.saturating_sub(1);
        } else if tag_is_italic(tag) {
            self.flush_continue(sink)?;
            self.italic_depth = self.italic_depth.saturating_sub(1);
        } else if tag_name_is(tag, "sup") {
            self.sup_depth = self.sup_depth.saturating_sub(1);
        } else if tag_ends_block(tag) || (tag_is_figure(tag) && sink.wants_inline_images()) {
            if tag_name_is(tag, "li") {
                self.li_depth = self.li_depth.saturating_sub(1);
            }
            if self.white_space() == CssWhiteSpace::Pre && !self.pre_line_open {
                // Spacing before the end tag is not a line.
                self.block.clear();
                self.pre_leading_spaces = 0;
                self.deferred_star_runs_len = 0;
            }
            // Flush before the element's spacing is put back, so its last
            // line goes out like the others.
            self.flush(sink)?;
            if tag_name_is(tag, "pre") {
                self.pre_depth = self.pre_depth.saturating_sub(1);
            }
            self.align = self.inherited_align.unwrap_or(TextAlign::Justify);
        }
        Ok(true)
    }

    pub fn handle_text(
        &mut self,
        text: &str,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        if !self.in_body || self.skip_depth > 0 || self.visibility_hidden {
            return Ok(());
        }
        match self.white_space() {
            CssWhiteSpace::Normal => self.append_text_to_sink(text, sink, true),
            CssWhiteSpace::Pre => self.append_pre_text(text, sink, true, true),
            CssWhiteSpace::PreLine => self.append_pre_text(text, sink, true, false),
        }
    }

    pub fn handle_cdata(
        &mut self,
        text: &str,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        if !self.in_body || self.skip_depth > 0 || self.visibility_hidden {
            return Ok(());
        }
        match self.white_space() {
            CssWhiteSpace::Normal => self.append_text_to_sink(text, sink, false),
            CssWhiteSpace::Pre => self.append_pre_text(text, sink, false, true),
            CssWhiteSpace::PreLine => self.append_pre_text(text, sink, false, false),
        }
    }

    fn handle_markup_boundary(&mut self) {
        self.pre_after_cr = false;
        if self.in_body && self.skip_depth == 0 {
            self.pre_strip_leading_newline = false;
        }
    }

    /// The open block's role, style and alignment, and whether its
    /// paragraph takes the first-line indent.
    fn run(&self) -> BlockRun {
        let white_space = self.white_space();
        let align = match self.align {
            // Stretching a preformatted line would move its columns.
            TextAlign::Justify if white_space == CssWhiteSpace::Pre => TextAlign::Left,
            align => align,
        };
        BlockRun {
            role: self.role,
            style: style_for(self.bold_depth, self.italic_depth),
            align,
            // A line the book broke itself is not a paragraph's first.
            mode: match white_space {
                CssWhiteSpace::Pre | CssWhiteSpace::PreLine => TextMode::Preformatted,
                CssWhiteSpace::Normal if self.unindented => TextMode::Unindented,
                CssWhiteSpace::Normal => TextMode::Prose,
            },
        }
    }

    /// Maps a digit inside `<sup>` to its superscript form, so a note
    /// reference does not read as part of the word before it.
    fn sup_char(&self, ch: char) -> char {
        if self.sup_depth > 0 {
            superscript_digit(ch)
        } else {
            ch
        }
    }

    fn has_unsettled_stars(&self) -> bool {
        self.paragraph_open
            && self.para_stars != PARA_STARS_NONE
            && (self.para_stars & PARA_STARS_SETTLED) == 0
    }

    fn deferred_star_end(&self) -> usize {
        usize::from(self.deferred_star_runs_len)
            .checked_sub(1)
            .map(|last| {
                unpack_star_run(self.deferred_star_runs[last])
                    .0
                    .min(self.block.len())
            })
            .unwrap_or(0)
    }

    fn drain_deferred_star_runs(
        &mut self,
        base: BlockRun,
        paragraph_end: bool,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        let count = usize::from(self.deferred_star_runs_len);
        self.deferred_star_runs_len = 0;
        let mut start = 0usize;
        for i in 0..count {
            let (end, style) = unpack_star_run(self.deferred_star_runs[i]);
            let end = end.min(self.block.len());
            if end > start {
                let piece = &self.block.as_str()[start..end];
                if !piece.trim_matches(is_html_space).is_empty() {
                    push_run_at(
                        sink,
                        &mut self.stream_offset,
                        piece,
                        BlockRun { style, ..base },
                        false,
                    )?;
                }
                start = end;
            }
        }
        let tail = &self.block.as_str()[start..];
        if paragraph_end {
            if tail.trim_matches(is_html_space).is_empty() {
                self.block.clear();
                push_run_at(sink, &mut self.stream_offset, "", base, true)
            } else {
                let res = push_run_at(sink, &mut self.stream_offset, tail, base, true);
                self.block.clear();
                res
            }
        } else if tail.is_empty() {
            self.block.clear();
            Ok(())
        } else if tail.trim_matches(is_html_space).is_empty() {
            self.block.clear();
            let _ = self.block.push(' ');
            Ok(())
        } else {
            let res = push_run_at(sink, &mut self.stream_offset, tail, base, false);
            self.block.clear();
            res
        }
    }

    fn flush_deferred_star_runs(
        &mut self,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        if self.deferred_star_runs_len == 0 {
            return Ok(());
        }
        let base = self.run();
        self.drain_deferred_star_runs(base, false, sink)
    }

    fn commit_deferred_stars(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        if self.has_unsettled_stars() {
            self.para_stars |= PARA_STARS_SETTLED;
            self.before_text(sink)?;
        }
        self.flush_deferred_star_runs(sink)
    }

    /// Pushes one character onto the open block. A full block goes to the
    /// sink first, split at its last word when it has one. Returns `false`
    /// when the character fits no block at all.
    fn push_text_char(
        &mut self,
        ch: char,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<bool, XhtmlError> {
        if self.block.push(ch).is_ok() {
            return Ok(true);
        }
        self.commit_deferred_stars(sink)?;
        self.para_stars = PARA_STARS_NONE;
        if self.block.push(ch).is_ok() {
            return Ok(true);
        }
        let run = self.run();
        flush_sink_block_at_word_boundary(&mut self.block, run, sink, &mut self.stream_offset)?;
        if self.block.push(ch).is_ok() {
            return Ok(true);
        }
        flush_sink_block_continue(&mut self.block, run, sink, &mut self.stream_offset)?;
        Ok(self.block.push(ch).is_ok())
    }

    fn append_text_to_sink(
        &mut self,
        text: &str,
        sink: &mut impl XhtmlBlockSink,
        decode_entities: bool,
    ) -> Result<(), XhtmlError> {
        let mut previous_space = self
            .block
            .as_str()
            .chars()
            .last()
            .map(is_html_space)
            .unwrap_or(false);
        let mut cursor = 0usize;
        while cursor < text.len() {
            let rest = &text[cursor..];
            let Some((ch, advance)) = next_text_char(rest, decode_entities) else {
                break;
            };
            if is_html_space(ch) {
                if !previous_space {
                    // A space always fits a block the sink has just taken.
                    let _ = self.push_text_char(' ', sink)?;
                    previous_space = true;
                }
            } else {
                let ch = self.sup_char(ch);
                if is_prose_invisible(ch) {
                    if !self.push_text_char(ch, sink)? {
                        break;
                    }
                    cursor += advance;
                    continue;
                }
                let track_decor = !self.in_heading()
                    && self.white_space() == CssWhiteSpace::Normal
                    && self.para_stars != PARA_STARS_NONE
                    && (self.paragraph_open
                        || !self
                            .block
                            .as_str()
                            .chars()
                            .any(|c| !is_html_space(c) && !is_prose_invisible(c)));
                if track_decor && (ch == '*' || ch.is_whitespace()) {
                    self.paragraph_open = true;
                    if ch == '*' {
                        let count = (self.para_stars & PARA_STARS_COUNT_MASK)
                            .saturating_add(1)
                            .min(3);
                        self.para_stars = (self.para_stars & PARA_STARS_SETTLED) | count;
                    }
                } else {
                    self.para_stars = PARA_STARS_NONE;
                    self.before_text(sink)?;
                    self.flush_deferred_star_runs(sink)?;
                }
                if !self.push_text_char(ch, sink)? {
                    break;
                }
                previous_space = false;
            }
            cursor += advance;
        }
        Ok(())
    }

    /// Preformatted text. Each source line is a paragraph that takes no
    /// indent, and wraps when it is wider than the page. With `keep_spaces`
    /// a space that opens a line or follows another is stored as a no-break
    /// space, which the layout neither collapses nor breaks at, and a tab is
    /// four spaces. Without it, as under `white-space: pre-line`, spacing
    /// inside a line collapses to one space.
    fn append_pre_text(
        &mut self,
        text: &str,
        sink: &mut impl XhtmlBlockSink,
        decode_entities: bool,
        keep_spaces: bool,
    ) -> Result<(), XhtmlError> {
        let mut cursor = 0usize;
        while cursor < text.len() {
            let rest = &text[cursor..];
            let Some((ch, advance)) = next_text_char(rest, decode_entities) else {
                break;
            };
            cursor += advance;
            let after_cr = core::mem::replace(&mut self.pre_after_cr, ch == '\r');
            match ch {
                '\n' if after_cr => {}
                '\r' | '\n' => self.end_pre_line(sink)?,
                '\t' | ' ' | '\u{000C}' if !keep_spaces => {
                    self.pre_strip_leading_newline = false;
                    if self.pre_line_open && !self.pre_after_space {
                        self.pre_after_space = true;
                        let _ = self.push_text_char(' ', sink)?;
                    }
                }
                '\t' => {
                    for _ in 0..4 {
                        self.push_pre_space(sink)?;
                    }
                }
                ' ' | '\u{000C}' => self.push_pre_space(sink)?,
                ch if ch == '\u{00AD}' || crate::text::is_dropped_layout_char(ch) => {
                    self.pre_strip_leading_newline = false;
                    if ch == '\u{00AD}' && self.pre_line_open && !self.pre_after_space {
                        let _ = self.push_text_char(ch, sink)?;
                    }
                }
                _ => {
                    self.para_stars = PARA_STARS_NONE;
                    self.before_text(sink)?;
                    self.flush_deferred_star_runs(sink)?;
                    self.flush_pre_leading_spaces(sink)?;
                    self.pre_line_open = true;
                    self.pre_strip_leading_newline = false;
                    self.pre_after_space = false;
                    if !self.push_text_char(self.sup_char(ch), sink)? {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn flush_pre_leading_spaces(
        &mut self,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        let count = core::mem::take(&mut self.pre_leading_spaces);
        for _ in 0..count {
            let _ = self.push_text_char(NO_BREAK_SPACE, sink)?;
        }
        Ok(())
    }

    fn push_pre_space(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        self.pre_strip_leading_newline = false;
        let after_space = self.pre_after_space;
        self.pre_after_space = true;
        if !self.pre_line_open {
            self.pre_leading_spaces = self
                .pre_leading_spaces
                .checked_add(1)
                .ok_or(XhtmlError::TooManyRuns)?;
            return Ok(());
        }
        let ch = if after_space { NO_BREAK_SPACE } else { ' ' };
        let _ = self.push_text_char(ch, sink)?;
        Ok(())
    }

    /// A line break in preformatted text. The one right after an opening
    /// `<pre>` tag is not a line, as in HTML's `<pre>`. A blank line further
    /// in (or opening a CSS-preformatted element) is kept as a line holding
    /// one no-break space, which the layout does not drop.
    fn end_pre_line(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        if self.pre_strip_leading_newline && self.block.is_empty() && self.pre_leading_spaces == 0 {
            self.pre_strip_leading_newline = false;
            return Ok(());
        }
        self.pre_strip_leading_newline = false;
        if !self.pre_line_open {
            self.para_stars = PARA_STARS_NONE;
            self.before_text(sink)?;
            self.flush_deferred_star_runs(sink)?;
            if self.pre_leading_spaces > 0 {
                self.flush_pre_leading_spaces(sink)?;
            } else if self.block.is_empty() && !self.pre_after_space {
                // A truly blank line has no characters yet; one no-break space keeps it.
                self.deferred_star_runs_len = 0;
                let _ = self.block.push(NO_BREAK_SPACE);
            }
        }
        self.flush(sink)
    }

    pub fn finish(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        self.flush(sink)
    }

    fn flush(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        let was_decor =
            self.para_stars != PARA_STARS_NONE && (self.para_stars & PARA_STARS_COUNT_MASK) == 3;
        let had_deferred = self.has_unsettled_stars();
        self.para_stars = 0;
        if was_decor {
            self.forget_margins();
        } else if had_deferred {
            self.before_text(sink)?;
        }
        self.float_left_block = false;
        self.pre_line_open = false;
        self.pre_leading_spaces = 0;
        self.pre_strip_leading_newline = false;
        self.pre_after_space = false;
        self.paragraph_open = false;
        let run = self.run();
        if self.deferred_star_runs_len == 0 {
            flush_sink_block(&mut self.block, run, sink, &mut self.stream_offset)
        } else {
            self.drain_deferred_star_runs(run, true, sink)
        }
    }

    /// An image that joins its paragraph: the open run ends, and the image
    /// goes to the sink. Out of line, so a book whose sink keeps images out
    /// of its lines parses in the frames it always did.
    #[inline(never)]
    fn push_inline_image(
        &mut self,
        src: &str,
        alt: Option<&str>,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        let run = self.run();
        let mut context = ImageContext {
            leading_spaces: self.pre_leading_spaces,
            mode: run.mode,
            role: run.role,
            style: run.style,
            align: run.align,
            resolved: None,
        };
        if self.has_unsettled_stars() {
            if let Some(taken) = sink.prepare_after_stars(src, alt, &mut context)? {
                self.stream_offset = self.stream_offset.saturating_add(taken);
                return Ok(());
            }
        }
        self.commit_deferred_stars(sink)?;
        self.para_stars = PARA_STARS_NONE;
        self.end_run_before_image(sink)?;
        let pending_break = self.pending_scene_break();
        let (taken, visible) = sink.push_image_with_break(
            src,
            alt,
            self.float_left_block,
            self.stream_offset,
            pending_break,
            Some(context),
        )?;
        self.stream_offset = self.stream_offset.saturating_add(taken);
        if visible && taken > 0 {
            self.finish_image_margins(pending_break);
            self.pre_after_space = false;
            self.pre_leading_spaces = 0;
            if sink.wants_inline_images() {
                self.paragraph_open = true;
                if self.white_space() != CssWhiteSpace::Normal {
                    self.pre_line_open = true;
                    self.pre_strip_leading_newline = false;
                }
            }
        }
        Ok(())
    }

    /// Ends the open run, not its paragraph, ahead of an image that joins
    /// the paragraph. A run of nothing but spaces still goes to the sink as
    /// one space, so the space stays before the image rather than moving
    /// after it, as it would between two styled runs.
    fn end_run_before_image(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        if self.white_space() == CssWhiteSpace::Pre && !self.pre_line_open && self.block.is_empty()
        {
            return Ok(());
        }
        if !self.block.as_str().trim_matches(is_html_space).is_empty() {
            return self.flush_continue(sink);
        }
        if self.block.is_empty() {
            return Ok(());
        }
        self.block.clear();
        let run = self.run();
        push_run_at(sink, &mut self.stream_offset, " ", run, false)
    }

    fn flush_continue(&mut self, sink: &mut impl XhtmlBlockSink) -> Result<(), XhtmlError> {
        let run = self.run();
        if !self.paragraph_open
            && self.white_space() == CssWhiteSpace::Normal
            && !self.block.is_empty()
            && self
                .block
                .as_str()
                .chars()
                .all(|c| is_html_space(c) || is_prose_invisible(c))
        {
            self.block.clear();
            return Ok(());
        }
        if self.white_space() == CssWhiteSpace::Pre
            && !self.pre_line_open
            && !self.block.is_empty()
            && self
                .block
                .as_str()
                .chars()
                .all(|c| c == NO_BREAK_SPACE || is_html_space(c))
        {
            return Ok(());
        }
        // Preserve a space-only style run without binding ordinary words
        // that follow a style change to the preceding word.
        if self.white_space() == CssWhiteSpace::Pre && self.block.as_str() == " " {
            self.block.clear();
            return push_run_at(sink, &mut self.stream_offset, " ", run, false);
        }
        if self.has_unsettled_stars() {
            let start = self.deferred_star_end();
            let tail = &self.block.as_str()[start..];
            if !tail.trim_matches(is_html_space).is_empty() {
                if usize::from(self.deferred_star_runs_len) < self.deferred_star_runs.len() {
                    self.deferred_star_runs[usize::from(self.deferred_star_runs_len)] =
                        pack_star_run(self.block.len(), run.style);
                    self.deferred_star_runs_len += 1;
                    return Ok(());
                }
                self.commit_deferred_stars(sink)?;
                return Ok(());
            }
            if !tail.is_empty() {
                self.block.truncate(start);
                let _ = self.block.push(' ');
            }
            return Ok(());
        }
        if self.paragraph_open
            && !self.block.is_empty()
            && self.block.as_str().trim_matches(is_html_space).is_empty()
        {
            self.block.clear();
            let _ = self.block.push(' ');
            return Ok(());
        }
        self.commit_deferred_stars(sink)?;
        flush_sink_block_continue(&mut self.block, run, sink, &mut self.stream_offset)
    }

    fn skip_tag_matches(&self, tag: &str) -> bool {
        let Some(stored) = self.skip_tag.as_ref() else {
            return false;
        };
        tag_local_name(tag)
            .map(|name| bounded_skip_name(name).as_str() == stored.as_str())
            .unwrap_or(false)
    }

    fn block_holds_only_list_marker(&self) -> bool {
        let trimmed = self.block.as_str().trim_matches(is_html_space);
        if trimmed == "-" {
            return true;
        }
        if let Some(digits) = trimmed.strip_suffix('.') {
            return !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
        }
        false
    }
}

fn media_query_applies(tokens: [&str; 2], token_count: usize, has_parens: bool) -> bool {
    if has_parens {
        return false;
    }
    match token_count {
        1 => tokens[0].eq_ignore_ascii_case("all") || tokens[0].eq_ignore_ascii_case("screen"),
        2 if tokens[0].eq_ignore_ascii_case("only") => {
            tokens[1].eq_ignore_ascii_case("all") || tokens[1].eq_ignore_ascii_case("screen")
        }
        2 if tokens[0].eq_ignore_ascii_case("not") => {
            let kind = tokens[1];
            kind.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !kind.eq_ignore_ascii_case("all")
                && !kind.eq_ignore_ascii_case("screen")
                && !kind.eq_ignore_ascii_case("not")
                && !kind.eq_ignore_ascii_case("only")
                && !kind.eq_ignore_ascii_case("and")
                && !kind.eq_ignore_ascii_case("or")
        }
        _ => false,
    }
}

/// Returns whether a stylesheet's `type` attribute permits CSS loading.
/// Omitted, empty, or `"text/css"` (ignoring MIME parameters) applies.
fn css_type_applies(kind: Option<&str>) -> bool {
    kind.is_none_or(|kind| {
        let trimmed = kind.trim();
        if trimmed.is_empty() {
            return true;
        }
        let mime = trimmed.split(';').next().unwrap_or("").trim();
        mime.eq_ignore_ascii_case("text/css")
    })
}

/// Decodes XML/HTML entities in an attribute value into `out`, returning
/// `false` if the decoded text would overflow `N` bytes.
fn decode_attr_into<const N: usize>(raw: &str, out: &mut heapless::String<N>) -> bool {
    out.clear();
    let mut cursor = 0usize;
    while cursor < raw.len() {
        let Some((ch, advance)) = next_attr_char(&raw[cursor..]) else {
            break;
        };
        if out.push(ch).is_err() {
            out.clear();
            return false;
        }
        cursor += advance;
    }
    true
}

/// Returns whether a stylesheet's `media` attribute applies to the reader
/// screen. Omitted or empty/comment-only `media` applies unconditionally.
fn media_applies(media: Option<&str>) -> bool {
    let Some(media) = media else {
        return true;
    };
    let bytes = media.as_bytes();
    let mut i = 0usize;
    let mut saw_comma = false;
    let mut saw_any_content = false;
    let mut tokens = [""; 2];
    let mut token_count = 0usize;
    let mut has_parens = false;
    let mut paren_depth = 0u16;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            saw_any_content = true;
            has_parens = true;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 1;
                    if let Some(ch) = media[i..].chars().next() {
                        i += ch.len_utf8();
                        if ch == '\r' && bytes.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    continue;
                }
                let ch = media[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8();
                if ch as u32 == u32::from(quote) {
                    break;
                }
            }
            continue;
        }
        if bytes[i] == b',' {
            if paren_depth > 0 {
                i += 1;
                continue;
            }
            saw_comma = true;
            if media_query_applies(tokens, token_count, has_parens) {
                return true;
            }
            token_count = 0;
            has_parens = false;
            i += 1;
            continue;
        }
        saw_any_content = true;
        if bytes[i] == b'(' {
            has_parens = true;
            paren_depth = paren_depth.saturating_add(1);
            i += 1;
            continue;
        }
        if bytes[i] == b')' {
            has_parens = true;
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 1;
                if let Some(ch) = media[i..].chars().next() {
                    if !matches!(ch, '\n' | '\r' | '\x0c') {
                        i += ch.len_utf8();
                    }
                }
                continue;
            }
            if bytes[i].is_ascii_whitespace()
                || matches!(bytes[i], b',' | b'(' | b')' | b'"' | b'\'')
                || (bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*'))
            {
                break;
            }
            let ch = media[i..].chars().next().unwrap_or('\0');
            i += ch.len_utf8();
        }
        if token_count < tokens.len() {
            tokens[token_count] = &media[start..i];
        }
        token_count += 1;
    }
    if !saw_comma && !saw_any_content {
        return true;
    }
    media_query_applies(tokens, token_count, has_parens)
}

/// Skip-tag names are stored owned (streaming input has no stable slice
/// to borrow); both the opening and closing side truncate identically so
/// overlong names still pair up.
fn bounded_skip_name(name: &str) -> heapless::String<SKIP_TAG_NAME_BYTES> {
    let mut out = heapless::String::new();
    for ch in name.chars() {
        if out.push(ch).is_err() {
            break;
        }
    }
    out
}

/// Whether a nav-document start tag opens a subtree whose links are not
/// table-of-contents entries. Both EPUB 3 nav parsers share it, so the
/// buffered and streamed paths agree on what a TOC holds.
fn nav_skip_starts(tag: &str) -> bool {
    tag_name_is(tag, "head")
        || tag_name_is(tag, "style")
        || tag_name_is(tag, "script")
        || tag_name_is(tag, "svg")
        || tag_is_hidden_from_view(tag)
}

pub fn parse_epub3_nav_to_sink(xhtml: &str, sink: &mut impl EpubTocSink) -> Result<(), TocError> {
    let mut cursor = XmlCursor::new(xhtml);
    let body_required = xhtml.contains("<body") || xhtml.contains(":body");
    let mut in_body = !body_required;
    let mut in_nav = false;
    let mut skip_depth = 0u8;
    let mut skip_tag: Option<&str> = None;
    let mut list_depth = 0u8;
    let mut linked_depth = 0u8;
    let mut linked_depth_stack = [0u8; 8];
    let mut li_has_link = 0u8;
    let mut href: Option<&str> = None;
    let mut title = heapless::String::<160>::new();
    let mut level = 0u8;

    while let Some(token) = cursor.next_token() {
        match token {
            Token::Start(tag) if tag_name_is(tag, "body") => in_body = true,
            Token::End(tag) if tag_name_is(tag, "body") => in_body = false,
            Token::Start(tag) if skip_depth > 0 => {
                // Only a matching close ends this skipped subtree. Nested
                // elements with the same name need their own matching closes;
                // empty elements do not contribute to the outstanding depth.
                if skip_tag.is_some_and(|name| tag_name_is(tag, name)) && !tag_is_void(tag) {
                    skip_depth = skip_depth.checked_add(1).ok_or(TocError::NestingTooDeep)?;
                }
            }
            Token::Start(tag) if skip_depth == 0 && nav_skip_starts(tag) && !tag_is_void(tag) => {
                skip_tag = tag_local_name(tag);
                skip_depth = skip_depth.saturating_add(1);
            }
            Token::End(tag) if skip_tag.map(|name| tag_name_is(tag, name)).unwrap_or(false) => {
                skip_depth = skip_depth.saturating_sub(1);
                if skip_depth == 0 {
                    skip_tag = None;
                }
            }
            _ if !in_body || skip_depth > 0 => {}
            Token::Start(tag) if tag_name_is(tag, "nav") => {
                in_nav = nav_start_is_toc(tag);
                if in_nav {
                    list_depth = 0;
                    linked_depth = 0;
                    linked_depth_stack = [0u8; 8];
                    li_has_link = 0;
                }
            }
            Token::End(tag) if tag_name_is(tag, "nav") => in_nav = false,
            Token::Start(tag) if in_nav && tag_name_is(tag, "ol") => {
                let parent_has_link = list_depth > 0
                    && list_depth <= 8
                    && (li_has_link & (1 << (list_depth - 1))) != 0;
                let new_linked_depth = if parent_has_link {
                    linked_depth.saturating_add(1)
                } else {
                    linked_depth
                };
                if (list_depth as usize) < linked_depth_stack.len() {
                    linked_depth_stack[list_depth as usize] = new_linked_depth;
                    li_has_link &= !(1 << list_depth);
                }
                linked_depth = new_linked_depth;
                list_depth = list_depth.saturating_add(1);
            }
            Token::End(tag) if in_nav && tag_name_is(tag, "ol") => {
                list_depth = list_depth.saturating_sub(1);
                linked_depth =
                    if list_depth > 0 && (list_depth as usize) <= linked_depth_stack.len() {
                        linked_depth_stack[list_depth as usize - 1]
                    } else {
                        0
                    };
            }
            Token::Start(tag) if in_nav && tag_name_is(tag, "li") => {
                if list_depth > 0 && list_depth <= 8 {
                    li_has_link &= !(1 << (list_depth - 1));
                }
            }
            Token::End(tag) if in_nav && tag_name_is(tag, "li") => {
                if list_depth > 0 && list_depth <= 8 {
                    li_has_link &= !(1 << (list_depth - 1));
                }
            }
            Token::Start(tag) if in_nav && tag_name_is(tag, "a") => {
                href = attr_value(tag, "href");
                title.clear();
                level = linked_depth.saturating_add(1).max(1);
            }
            Token::Text(text) if href.is_some() => append_owned_text(&mut title, text),
            Token::Cdata(text) if href.is_some() => {
                append_text_until_full(&mut title, text);
            }
            Token::End(tag) if href.is_some() && tag_name_is(tag, "a") => {
                if let Some(found_href) = href.take() {
                    let text = title.as_str().trim_matches(is_html_space);
                    if !text.is_empty() && !found_href.is_empty() {
                        sink.push_toc(text, found_href, level)?;
                        if list_depth > 0 && list_depth <= 8 {
                            li_has_link |= 1 << (list_depth - 1);
                        }
                    }
                }
                title.clear();
            }
            _ => {}
        }
    }

    Ok(())
}

pub fn parse_epub2_ncx_to_sink(ncx: &str, sink: &mut impl EpubTocSink) -> Result<(), TocError> {
    let mut cursor = XmlCursor::new(ncx);
    let mut nav_depth = 0u8;
    let mut item_open = false;
    let mut item_pushed = false;
    let mut in_text = false;
    let mut title = heapless::String::<160>::new();
    let mut href: Option<&str> = None;

    while let Some(token) = cursor.next_token() {
        match token {
            Token::Start(tag) if tag_name_is(tag, "navPoint") => {
                if item_open && !item_pushed {
                    push_pending_ncx_item(sink, title.as_str(), href, nav_depth)?;
                }
                nav_depth = nav_depth.saturating_add(1);
                item_open = true;
                item_pushed = false;
                in_text = false;
                title.clear();
                href = None;
            }
            Token::End(tag) if tag_name_is(tag, "navPoint") => {
                if item_open && !item_pushed {
                    push_pending_ncx_item(sink, title.as_str(), href, nav_depth)?;
                }
                nav_depth = nav_depth.saturating_sub(1);
                item_open = nav_depth > 0;
                item_pushed = false;
                in_text = false;
                title.clear();
                href = None;
            }
            Token::Start(tag) if item_open && tag_name_is(tag, "text") => in_text = true,
            Token::End(tag) if tag_name_is(tag, "text") => in_text = false,
            Token::Start(tag) if item_open && tag_name_is(tag, "content") => {
                href = attr_value(tag, "src");
                if !item_pushed && !title.as_str().trim_matches(is_html_space).is_empty() {
                    push_pending_ncx_item(sink, title.as_str(), href, nav_depth)?;
                    item_pushed = true;
                }
            }
            Token::Text(text) if in_text => append_owned_text(&mut title, text),
            Token::Cdata(text) if in_text => {
                append_text_until_full(&mut title, text);
            }
            _ => {}
        }
    }

    Ok(())
}

fn push_pending_ncx_item(
    sink: &mut impl EpubTocSink,
    title: &str,
    href: Option<&str>,
    level: u8,
) -> Result<(), TocError> {
    let title = title.trim_matches(is_html_space);
    let href = href.unwrap_or("").trim_matches(is_html_space);
    if title.is_empty() || href.is_empty() {
        return Ok(());
    }
    sink.push_toc(title, href, level.max(1))
}

// === Streaming TOC parsing ===
//
// The slice-based parsers above require the full NCX/nav file to fit in a
// single RAM buffer. For books with large tables of contents (HPMOR's NCX is
// 53 KB, well over the 24 KB XHTML scratch on the C3) that's a hard ceiling.
// The streaming variants below consume bytes incrementally from a `ByteStream`
// using a small XML tokenizer with bounded internal buffers, so peak memory is
// a function of the longest single tag/title rather than the file size.

const STREAM_TAG_BUF_BYTES: usize = 1024;
const STREAM_TEXT_CHUNK_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TocStreamError {
    Tokenizer,
    Toc(TocError),
}

impl From<TocError> for TocStreamError {
    fn from(value: TocError) -> Self {
        Self::Toc(value)
    }
}

#[derive(Clone, Copy)]
enum TokState {
    Text,
    Tag,
    TagQuoted(u8),
    SkipLinkValue(u8),
    Instruction(bool), // The preceding byte was '?'
    Comment(u8),       // Consecutive trailing dashes, capped at two.
    Cdata(u8),         // Consecutive trailing brackets, capped at two.
}

enum TokEvent<'a> {
    StartTag(&'a str),
    EndTag(&'a str),
    Text(&'a str),
    Cdata(&'a str),
    MarkupBoundary,
    TagOverflow {
        tag: &'a str,
        is_end: bool,
        name_ended: bool,
        self_closing: bool,
    },
}

/// Longest text suffix held back at a forced mid-text flush so an HTML
/// entity is never split across two Text events ("&#x10FFFF;" is 10
/// bytes; named entities top out around "&hellip;").
const STREAM_ENTITY_HOLDBACK_BYTES: usize = 12;

/// Byte-level XML tokenizer. Emits StartTag/EndTag/Text events with all
/// content held in bounded internal buffers — never borrows from the caller's
/// input. Comments are skipped through `-->`, including across input chunks;
/// their quotes and markup are not parsed. Processing instructions end at
/// `?>`. Doctype handling remains limited to a single tag.
///
/// Text accumulates as raw bytes: a forced flush when the buffer fills
/// holds back incomplete UTF-8 sequences and incomplete entities, so the
/// emitted `&str` chunks are always valid UTF-8 and never split an
/// entity, regardless of how the input is chunked.
pub struct StreamingXmlTokenizer {
    state: TokState,
    /// The tag's bytes as they arrive, read as UTF-8 once the tag closes:
    /// pushed one byte per `char` they would come out Latin-1, and an
    /// `alt` or `href` with a character past ASCII would name something
    /// else.
    tag_buf: heapless::Vec<u8, STREAM_TAG_BUF_BYTES>,
    text_buf: heapless::Vec<u8, STREAM_TEXT_CHUNK_BYTES>,
    tag_overflow: bool,
    tag_last_non_ws_slash: bool,
}

impl Default for StreamingXmlTokenizer {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingXmlTokenizer {
    pub fn new() -> Self {
        Self {
            state: TokState::Text,
            tag_buf: heapless::Vec::new(),
            text_buf: heapless::Vec::new(),
            tag_overflow: false,
            tag_last_non_ws_slash: false,
        }
    }

    pub fn feed_ncx(
        &mut self,
        bytes: &[u8],
        parser: &mut NcxStreamParser,
        sink: &mut impl EpubTocSink,
    ) -> Result<(), TocStreamError> {
        self.feed(bytes, &mut |event| parser.handle(event, sink))
    }

    pub fn finish_ncx(
        &mut self,
        parser: &mut NcxStreamParser,
        sink: &mut impl EpubTocSink,
    ) -> Result<(), TocStreamError> {
        self.finish(&mut |event| parser.handle(event, sink))
    }

    pub fn feed_nav(
        &mut self,
        bytes: &[u8],
        parser: &mut Epub3NavStreamParser,
        sink: &mut impl EpubTocSink,
    ) -> Result<(), TocStreamError> {
        self.feed(bytes, &mut |event| parser.handle(event, sink))
    }

    pub fn finish_nav(
        &mut self,
        parser: &mut Epub3NavStreamParser,
        sink: &mut impl EpubTocSink,
    ) -> Result<(), TocStreamError> {
        self.finish(&mut |event| parser.handle(event, sink))
    }

    /// Feeds a chapter's next bytes. The caller starts each chapter with
    /// [`CssRules::begin_chapter`] when it passes a rule table.
    pub fn feed_xhtml_blocks(
        &mut self,
        bytes: &[u8],
        parser: &mut XhtmlBlockStreamParser,
        mut css: Option<&mut CssRules<'_>>,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        self.feed(bytes, &mut |event| match event {
            TokEvent::StartTag(tag) => parser.handle_start(tag, css.as_deref_mut(), sink),
            TokEvent::EndTag(tag) => parser.end_event(tag, css.as_deref_mut(), sink),
            TokEvent::Text(text) => parser.text_event(text, css.as_deref_mut(), sink, true),
            TokEvent::Cdata(text) => parser.text_event(text, css.as_deref_mut(), sink, false),
            TokEvent::MarkupBoundary => {
                parser.handle_markup_boundary();
                Ok(())
            }
            TokEvent::TagOverflow {
                tag,
                is_end,
                name_ended,
                self_closing,
            } => {
                if !name_ended {
                    return Err(XhtmlError::NestingTooDeep);
                }
                let name = tag
                    .split(|c: char| c.is_ascii_whitespace() || c == '/')
                    .next()
                    .unwrap_or("");
                if name.is_empty() {
                    return Err(XhtmlError::NestingTooDeep);
                }
                if is_end {
                    parser.end_event(name, css.as_deref_mut(), sink)
                } else {
                    parser.handle_start_tag(
                        complete_tag_prefix(tag),
                        self_closing,
                        true,
                        css.as_deref_mut(),
                        sink,
                    )
                }
            }
        })
    }

    pub fn finish_xhtml_blocks(
        &mut self,
        parser: &mut XhtmlBlockStreamParser,
        sink: &mut impl XhtmlBlockSink,
    ) -> Result<(), XhtmlError> {
        self.finish(&mut |event| match event {
            TokEvent::StartTag(_)
            | TokEvent::EndTag(_)
            | TokEvent::MarkupBoundary
            | TokEvent::TagOverflow { .. } => Ok(()),
            TokEvent::Text(text) => parser.handle_text(text, sink),
            TokEvent::Cdata(text) => parser.handle_cdata(text, sink),
        })?;
        parser.finish(sink)
    }

    fn feed<F, E>(&mut self, bytes: &[u8], emit: &mut F) -> Result<(), E>
    where
        F: FnMut(TokEvent<'_>) -> Result<(), E>,
    {
        for &byte in bytes {
            self.consume(byte, emit)?;
        }
        Ok(())
    }

    fn finish<F, E>(&mut self, emit: &mut F) -> Result<(), E>
    where
        F: FnMut(TokEvent<'_>) -> Result<(), E>,
    {
        if let TokState::Cdata(brackets) = self.state {
            for _ in 0..brackets {
                self.push_text_byte(b']', emit)?;
            }
            self.flush_text(emit, true)?;
        } else if matches!(self.state, TokState::Text) {
            self.flush_text(emit, true)?;
        } else if matches!(self.state, TokState::Tag | TokState::TagQuoted(_)) && self.tag_overflow
        {
            let raw = match core::str::from_utf8(&self.tag_buf) {
                Ok(tag) => tag,
                Err(_) => {
                    self.drop_invalid_tag_bytes();
                    core::str::from_utf8(&self.tag_buf).unwrap_or_default()
                }
            };
            let trimmed = raw.trim();
            if !(trimmed.starts_with('!') || trimmed.starts_with('?')) {
                let is_end = trimmed.starts_with('/');
                let after_slash = raw
                    .trim_start()
                    .strip_prefix('/')
                    .unwrap_or(raw.trim_start())
                    .trim_start();
                let name_ended = after_slash
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b == b'/');
                let tag = after_slash.trim_end();
                if !tag.is_empty() {
                    emit(TokEvent::TagOverflow {
                        tag,
                        is_end,
                        name_ended,
                        self_closing: false,
                    })?;
                }
            }
        }
        Ok(())
    }

    fn consume<F, E>(&mut self, byte: u8, emit: &mut F) -> Result<(), E>
    where
        F: FnMut(TokEvent<'_>) -> Result<(), E>,
    {
        match self.state {
            TokState::Text => {
                if byte == b'<' {
                    self.flush_text(emit, true)?;
                    self.state = TokState::Tag;
                    self.tag_buf.clear();
                    self.tag_overflow = false;
                    self.tag_last_non_ws_slash = false;
                } else {
                    self.push_text_byte(byte, emit)?;
                }
            }
            TokState::Tag => {
                if byte == b'>' {
                    let raw = match core::str::from_utf8(&self.tag_buf) {
                        Ok(tag) => tag,
                        Err(_) => {
                            self.drop_invalid_tag_bytes();
                            core::str::from_utf8(&self.tag_buf).unwrap_or_default()
                        }
                    };
                    let tag = raw.trim();
                    if !(tag.starts_with('!') || tag.starts_with('?')) {
                        if self.tag_overflow {
                            let is_end = tag.starts_with('/');
                            let after_slash = raw
                                .trim_start()
                                .strip_prefix('/')
                                .unwrap_or(raw.trim_start())
                                .trim_start();
                            let name_ended = after_slash
                                .bytes()
                                .any(|b| b.is_ascii_whitespace() || b == b'/');
                            let tag = after_slash.trim_end();
                            if !tag.is_empty() {
                                emit(TokEvent::TagOverflow {
                                    tag,
                                    is_end,
                                    name_ended,
                                    self_closing: !is_end && self.tag_last_non_ws_slash,
                                })?;
                            }
                        } else if let Some(name) = tag.strip_prefix('/') {
                            emit(TokEvent::EndTag(name.trim()))?;
                        } else if !tag.is_empty() {
                            emit(TokEvent::StartTag(tag))?;
                        }
                    }
                    self.tag_buf.clear();
                    self.tag_overflow = false;
                    self.tag_last_non_ws_slash = false;
                    self.state = TokState::Text;
                } else if (byte == b'"' || byte == b'\'')
                    && !matches!(self.tag_buf.first(), Some(b'!' | b'?'))
                {
                    // Quotes in a comment or instruction are text, as in `tag_end`.
                    let skip = self.unused_link_value();
                    self.push_tag_byte(byte);
                    self.tag_last_non_ws_slash = false;
                    self.state = if skip {
                        TokState::SkipLinkValue(byte)
                    } else {
                        TokState::TagQuoted(byte)
                    };
                } else {
                    if !byte.is_ascii_whitespace() {
                        self.tag_last_non_ws_slash = byte == b'/';
                    }
                    self.push_tag_byte(byte);
                    if self.tag_buf.as_slice() == b"?" {
                        self.tag_buf.clear();
                        self.state = TokState::Instruction(false);
                    } else if self.tag_buf.as_slice() == b"!--" {
                        self.tag_buf.clear();
                        self.state = TokState::Comment(0);
                    } else if self.tag_buf.as_slice() == b"![CDATA[" {
                        self.tag_buf.clear();
                        self.state = TokState::Cdata(0);
                    }
                }
            }
            TokState::Instruction(after_question) => {
                if after_question && byte == b'>' {
                    self.state = TokState::Text;
                    emit(TokEvent::MarkupBoundary)?;
                } else {
                    self.state = TokState::Instruction(byte == b'?');
                }
            }
            TokState::SkipLinkValue(quote) => {
                if byte == quote {
                    self.push_tag_byte(byte);
                    self.state = TokState::Tag;
                }
            }
            TokState::Comment(dashes) => {
                if byte == b'-' {
                    self.state = TokState::Comment((dashes + 1).min(2));
                } else if byte == b'>' && dashes == 2 {
                    self.state = TokState::Text;
                    emit(TokEvent::MarkupBoundary)?;
                } else {
                    self.state = TokState::Comment(0);
                }
            }
            TokState::Cdata(brackets) => {
                if byte == b']' {
                    if brackets == 2 {
                        self.push_text_byte(b']', emit)?;
                    }
                    self.state = TokState::Cdata((brackets + 1).min(2));
                } else if byte == b'>' && brackets == 2 {
                    self.flush_text(emit, true)?;
                    self.state = TokState::Text;
                } else {
                    for _ in 0..brackets {
                        self.push_text_byte(b']', emit)?;
                    }
                    self.push_text_byte(byte, emit)?;
                    self.state = TokState::Cdata(0);
                }
            }
            TokState::TagQuoted(quote) => {
                self.push_tag_byte(byte);
                if byte == quote {
                    self.state = TokState::Tag;
                }
            }
        }
        Ok(())
    }

    /// Keep the quotes but spend no tag buffer on unrelated link values.
    /// A required attribute that overflows still rejects the entire link.
    fn unused_link_value(&self) -> bool {
        let bytes = self.tag_buf.as_slice().trim_ascii_start();
        let name = bytes
            .split(u8::is_ascii_whitespace)
            .next()
            .unwrap_or_default();
        if !name
            .rsplit(|&b| b == b':')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case(b"link"))
        {
            return false;
        }
        let Some(before) = bytes.trim_ascii_end().strip_suffix(b"=") else {
            return false;
        };
        let Some(attr) = before
            .trim_ascii_end()
            .rsplit(u8::is_ascii_whitespace)
            .next()
        else {
            return false;
        };
        ![b"rel".as_slice(), b"href", b"type", b"media", b"disabled"]
            .iter()
            .any(|key| attr.eq_ignore_ascii_case(key))
    }

    fn push_tag_byte(&mut self, byte: u8) {
        if self.tag_overflow {
            return;
        }
        if self.tag_buf.push(byte).is_err() {
            self.tag_overflow = true;
        }
    }

    /// Remove the bytes of a tag that are not UTF-8, as text skips them, so
    /// the element and its other attributes still read. Dropping the whole
    /// tag would lose a heading's role, or let a page-break marker's number
    /// into the text.
    fn drop_invalid_tag_bytes(&mut self) {
        let mut kept = 0usize;
        let mut at = 0usize;
        while let Some(rest) = self.tag_buf.get(at..).filter(|rest| !rest.is_empty()) {
            let (valid, invalid) = match core::str::from_utf8(rest) {
                Ok(_) => (rest.len(), 0),
                Err(error) => (
                    error.valid_up_to(),
                    error
                        .error_len()
                        .unwrap_or(rest.len() - error.valid_up_to()),
                ),
            };
            // `valid` never exceeds `rest`, so both ranges stay in the buffer.
            self.tag_buf
                .as_mut_slice()
                .copy_within(at..at + valid, kept);
            kept += valid;
            at += valid + invalid;
        }
        self.tag_buf.truncate(kept);
    }

    fn push_text_byte<F, E>(&mut self, byte: u8, emit: &mut F) -> Result<(), E>
    where
        F: FnMut(TokEvent<'_>) -> Result<(), E>,
    {
        if self.text_buf.push(byte).is_err() {
            self.flush_text(emit, false)?;
            let _ = self.text_buf.push(byte);
        }
        Ok(())
    }

    /// Emit buffered text as valid UTF-8. At a tag boundary the whole
    /// buffer drains (a malformed trailing sequence cannot be completed by
    /// later bytes and is dropped). At a forced mid-text flush, incomplete
    /// UTF-8 sequences and incomplete trailing entities are held back so
    /// later bytes can complete them. Invalid bytes are skipped.
    fn flush_text<F, E>(&mut self, emit: &mut F, at_tag_boundary: bool) -> Result<(), E>
    where
        F: FnMut(TokEvent<'_>) -> Result<(), E>,
    {
        let is_cdata = matches!(self.state, TokState::Cdata(_));
        loop {
            if self.text_buf.is_empty() {
                return Ok(());
            }
            let (valid_len, invalid_skip) = match core::str::from_utf8(&self.text_buf) {
                Ok(_) => (self.text_buf.len(), 0),
                Err(error) => (error.valid_up_to(), error.error_len().unwrap_or(0)),
            };
            if invalid_skip > 0 {
                if let Ok(text) = core::str::from_utf8(&self.text_buf[..valid_len]) {
                    if !text.is_empty() {
                        if is_cdata {
                            emit(TokEvent::Cdata(text))?;
                        } else {
                            emit(TokEvent::Text(text))?;
                        }
                    }
                }
                self.drain_text_prefix(valid_len + invalid_skip);
                continue;
            }

            let mut emit_len = valid_len;
            if !at_tag_boundary && !is_cdata {
                if let Ok(text) = core::str::from_utf8(&self.text_buf[..valid_len]) {
                    if let Some(amp) = text.rfind('&') {
                        let tail = &text[amp..];
                        if !tail.contains(';') && tail.len() <= STREAM_ENTITY_HOLDBACK_BYTES {
                            emit_len = amp;
                        }
                    }
                }
            }
            if emit_len > 0 {
                if let Ok(text) = core::str::from_utf8(&self.text_buf[..emit_len]) {
                    if !text.is_empty() {
                        if is_cdata {
                            emit(TokEvent::Cdata(text))?;
                        } else {
                            emit(TokEvent::Text(text))?;
                        }
                    }
                }
            }
            if at_tag_boundary {
                self.text_buf.clear();
            } else {
                self.drain_text_prefix(emit_len);
            }
            return Ok(());
        }
    }

    fn drain_text_prefix(&mut self, prefix_len: usize) {
        let len = self.text_buf.len();
        let prefix_len = prefix_len.min(len);
        self.text_buf.as_mut_slice().copy_within(prefix_len.., 0);
        self.text_buf.truncate(len - prefix_len);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NcxItemState {
    Closed,
    Open,
    Pushed,
}

pub struct NcxStreamParser {
    nav_depth: u8,
    item: NcxItemState,
    in_text: bool,
    title: heapless::String<160>,
    href: heapless::String<256>,
    href_set: bool,
}

impl Default for NcxStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl NcxStreamParser {
    pub fn new() -> Self {
        Self {
            nav_depth: 0,
            item: NcxItemState::Closed,
            in_text: false,
            title: heapless::String::new(),
            href: heapless::String::new(),
            href_set: false,
        }
    }

    fn handle(
        &mut self,
        event: TokEvent<'_>,
        sink: &mut impl EpubTocSink,
    ) -> Result<(), TocStreamError> {
        match event {
            TokEvent::StartTag(tag) if tag_name_is(tag, "navPoint") => {
                if matches!(self.item, NcxItemState::Open) {
                    self.flush_to_sink(sink)?;
                }
                self.nav_depth = self.nav_depth.saturating_add(1);
                self.item = NcxItemState::Open;
                self.in_text = false;
                self.title.clear();
                self.href.clear();
                self.href_set = false;
            }
            TokEvent::EndTag(tag) if tag_name_is(tag, "navPoint") => {
                if matches!(self.item, NcxItemState::Open) {
                    self.flush_to_sink(sink)?;
                }
                self.nav_depth = self.nav_depth.saturating_sub(1);
                self.item = if self.nav_depth > 0 {
                    NcxItemState::Open
                } else {
                    NcxItemState::Closed
                };
                self.in_text = false;
                self.title.clear();
                self.href.clear();
                self.href_set = false;
            }
            TokEvent::StartTag(tag)
                if matches!(self.item, NcxItemState::Open | NcxItemState::Pushed)
                    && tag_name_is(tag, "text") =>
            {
                self.in_text = true;
            }
            TokEvent::EndTag(tag) if tag_name_is(tag, "text") => {
                self.in_text = false;
            }
            TokEvent::StartTag(tag)
                if matches!(self.item, NcxItemState::Open) && tag_name_is(tag, "content") =>
            {
                if let Some(src) = attr_value(tag, "src") {
                    self.href.clear();
                    let _ = push_str_bounded(&mut self.href, src);
                    self.href_set = true;
                }
                if !self.title.as_str().trim_matches(is_html_space).is_empty() && self.href_set {
                    self.flush_to_sink(sink)?;
                    self.item = NcxItemState::Pushed;
                }
            }
            TokEvent::Text(text) if self.in_text => {
                append_owned_text(&mut self.title, text);
            }
            TokEvent::Cdata(text) if self.in_text => {
                append_text_until_full(&mut self.title, text);
            }
            _ => {}
        }
        Ok(())
    }

    fn flush_to_sink(&mut self, sink: &mut impl EpubTocSink) -> Result<(), TocStreamError> {
        let title = self.title.as_str().trim_matches(is_html_space);
        let href = self.href.as_str().trim_matches(is_html_space);
        if title.is_empty() || href.is_empty() {
            return Ok(());
        }
        sink.push_toc(title, href, self.nav_depth.max(1))?;
        Ok(())
    }
}

pub struct Epub3NavStreamParser {
    in_body: bool,
    body_required: bool,
    in_nav: bool,
    skip_depth: u8,
    skip_tag: Option<heapless::String<SKIP_TAG_NAME_BYTES>>,
    list_depth: u8,
    linked_depth: u8,
    linked_depth_stack: [u8; 8],
    li_has_link: u8,
    href: heapless::String<256>,
    href_set: bool,
    title: heapless::String<160>,
    level: u8,
}

impl Default for Epub3NavStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl Epub3NavStreamParser {
    pub fn new() -> Self {
        Self {
            in_body: true,
            body_required: false,
            in_nav: false,
            skip_depth: 0,
            skip_tag: None,
            list_depth: 0,
            linked_depth: 0,
            linked_depth_stack: [0u8; 8],
            li_has_link: 0,
            href: heapless::String::new(),
            href_set: false,
            title: heapless::String::new(),
            level: 0,
        }
    }

    /// Case-insensitive, like `tag_name_is` in [`parse_epub3_nav_to_sink`];
    /// both sides go through [`bounded_skip_name`], so an overlong name still
    /// pairs with its close.
    fn skip_tag_matches(&self, tag: &str) -> bool {
        let Some(stored) = self.skip_tag.as_ref() else {
            return false;
        };
        tag_local_name(tag)
            .map(|name| bounded_skip_name(name).eq_ignore_ascii_case(stored))
            .unwrap_or(false)
    }

    fn handle(
        &mut self,
        event: TokEvent<'_>,
        sink: &mut impl EpubTocSink,
    ) -> Result<(), TocStreamError> {
        match event {
            TokEvent::StartTag(tag) if tag_name_is(tag, "body") => {
                self.body_required = true;
                self.in_body = true;
            }
            TokEvent::EndTag(tag) if tag_name_is(tag, "body") => {
                self.in_body = false;
            }
            TokEvent::StartTag(tag) if self.skip_depth > 0 => {
                // Only a matching close ends this skipped subtree. Nested
                // elements with the same name need their own matching closes;
                // empty elements do not contribute to the outstanding depth.
                if self.skip_tag_matches(tag) && !tag_is_void(tag) {
                    self.skip_depth = self
                        .skip_depth
                        .checked_add(1)
                        .ok_or(TocError::NestingTooDeep)?;
                }
            }
            TokEvent::StartTag(tag) if nav_skip_starts(tag) && !tag_is_void(tag) => {
                self.skip_tag = tag_local_name(tag).map(bounded_skip_name);
                self.skip_depth = 1;
            }
            TokEvent::EndTag(tag) if self.skip_tag_matches(tag) => {
                self.skip_depth = self.skip_depth.saturating_sub(1);
                if self.skip_depth == 0 {
                    self.skip_tag = None;
                }
            }
            _ if (self.body_required && !self.in_body) || self.skip_depth > 0 => {}
            TokEvent::StartTag(tag) if tag_name_is(tag, "nav") => {
                self.in_nav = nav_start_is_toc(tag);
                if self.in_nav {
                    self.list_depth = 0;
                    self.linked_depth = 0;
                    self.linked_depth_stack = [0u8; 8];
                    self.li_has_link = 0;
                }
            }
            TokEvent::EndTag(tag) if tag_name_is(tag, "nav") => self.in_nav = false,
            TokEvent::StartTag(tag) if self.in_nav && tag_name_is(tag, "ol") => {
                let parent_has_link = self.list_depth > 0
                    && self.list_depth <= 8
                    && (self.li_has_link & (1 << (self.list_depth - 1))) != 0;
                let new_linked_depth = if parent_has_link {
                    self.linked_depth.saturating_add(1)
                } else {
                    self.linked_depth
                };
                if (self.list_depth as usize) < self.linked_depth_stack.len() {
                    self.linked_depth_stack[self.list_depth as usize] = new_linked_depth;
                    self.li_has_link &= !(1 << self.list_depth);
                }
                self.linked_depth = new_linked_depth;
                self.list_depth = self.list_depth.saturating_add(1);
            }
            TokEvent::EndTag(tag) if self.in_nav && tag_name_is(tag, "ol") => {
                self.list_depth = self.list_depth.saturating_sub(1);
                self.linked_depth = if self.list_depth > 0
                    && (self.list_depth as usize) <= self.linked_depth_stack.len()
                {
                    self.linked_depth_stack[self.list_depth as usize - 1]
                } else {
                    0
                };
            }
            TokEvent::StartTag(tag) if self.in_nav && tag_name_is(tag, "li") => {
                if self.list_depth > 0 && self.list_depth <= 8 {
                    self.li_has_link &= !(1 << (self.list_depth - 1));
                }
            }
            TokEvent::EndTag(tag) if self.in_nav && tag_name_is(tag, "li") => {
                if self.list_depth > 0 && self.list_depth <= 8 {
                    self.li_has_link &= !(1 << (self.list_depth - 1));
                }
            }
            TokEvent::StartTag(tag) if self.in_nav && tag_name_is(tag, "a") => {
                self.href.clear();
                self.href_set = false;
                if let Some(value) = attr_value(tag, "href") {
                    let _ = push_str_bounded(&mut self.href, value);
                    self.href_set = true;
                }
                self.title.clear();
                self.level = self.linked_depth.saturating_add(1).max(1);
            }
            TokEvent::Text(text) if self.href_set => {
                append_owned_text(&mut self.title, text);
            }
            TokEvent::Cdata(text) if self.href_set => {
                append_text_until_full(&mut self.title, text);
            }
            TokEvent::EndTag(tag) if self.href_set && tag_name_is(tag, "a") => {
                let title = self.title.as_str().trim_matches(is_html_space);
                let href = self.href.as_str().trim_matches(is_html_space);
                if !title.is_empty() && !href.is_empty() {
                    sink.push_toc(title, href, self.level)?;
                    if self.list_depth > 0 && self.list_depth <= 8 {
                        self.li_has_link |= 1 << (self.list_depth - 1);
                    }
                }
                self.title.clear();
                self.href.clear();
                self.href_set = false;
            }
            _ => {}
        }
        Ok(())
    }
}

fn push_str_bounded<const N: usize>(out: &mut heapless::String<N>, value: &str) -> Result<(), ()> {
    for ch in value.chars() {
        if out.push(ch).is_err() {
            return Err(());
        }
    }
    Ok(())
}

/// Parse an EPUB 2 NCX directly from a byte stream into an [`EpubTocSink`].
/// Memory use is bounded by the tokenizer's tag/text buffers; the whole file
/// is never resident in RAM.
pub fn parse_epub2_ncx_stream<R>(
    reader: &mut R,
    sink: &mut impl EpubTocSink,
) -> Result<(), TocStreamError>
where
    R: ByteStream,
{
    let mut tokenizer = StreamingXmlTokenizer::new();
    let mut parser = NcxStreamParser::new();
    let mut buf = [0u8; 512];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| TocStreamError::Tokenizer)?;
        if n == 0 {
            break;
        }
        let bytes = &buf[..n];
        tokenizer.feed(bytes, &mut |event| parser.handle(event, sink))?;
    }
    tokenizer.finish(&mut |event| parser.handle(event, sink))?;
    Ok(())
}

/// Parse an EPUB 3 nav document directly from a byte stream.
pub fn parse_epub3_nav_stream<R>(
    reader: &mut R,
    sink: &mut impl EpubTocSink,
) -> Result<(), TocStreamError>
where
    R: ByteStream,
{
    let mut tokenizer = StreamingXmlTokenizer::new();
    let mut parser = Epub3NavStreamParser::new();
    let mut buf = [0u8; 512];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| TocStreamError::Tokenizer)?;
        if n == 0 {
            break;
        }
        let bytes = &buf[..n];
        tokenizer.feed(bytes, &mut |event| parser.handle(event, sink))?;
    }
    tokenizer.finish(&mut |event| parser.handle(event, sink))?;
    Ok(())
}

/// Slice-backed [`ByteStream`] used by tests and the slice-based parser
/// wrappers below.
pub struct SliceByteStream<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> SliceByteStream<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }
}

impl ByteStream for SliceByteStream<'_> {
    type Error = ();

    fn read(&mut self, out: &mut [u8]) -> Result<usize, Self::Error> {
        let remaining = self.bytes.len().saturating_sub(self.cursor);
        let take = remaining.min(out.len());
        out[..take].copy_from_slice(&self.bytes[self.cursor..self.cursor + take]);
        self.cursor += take;
        Ok(take)
    }
}

pub fn tag_name_is(tag: &str, expected: &str) -> bool {
    tag_local_name(tag)
        .map(|name| name.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

fn tag_local_name(tag: &str) -> Option<&str> {
    let tag = tag.split_whitespace().next().unwrap_or(tag);
    Some(tag.trim_end_matches('/').rsplit(':').next().unwrap_or(tag))
}

/// Whether this `<nav>` start tag is the reading table of contents.
///
/// An EPUB 3 navigation document usually holds several `<nav>` elements:
/// `toc`, `page-list` (page markers like `i`, `ii`, `1`, `2`), landmarks, and
/// sometimes back-matter indices. Only the reading TOC lists chapters. EPUBs
/// are not consistent about where they put that meaning: some use `epub:type`,
/// others use ARIA/doc roles, labels, ids, or classes, so keep both the
/// positive and negative checks here.
fn nav_start_is_toc(tag: &str) -> bool {
    if let Some(value) = attr_value(tag, "epub:type") {
        return value
            .split_ascii_whitespace()
            .any(|word| word.eq_ignore_ascii_case("toc"));
    }

    if nav_attr_has_any(tag, "role", &["doc-toc", "toc"])
        || nav_attr_has_any(tag, "aria-label", &["toc", "contents", "tableofcontents"])
        || nav_attr_has_any(tag, "id", &["toc", "contents", "tableofcontents"])
        || nav_attr_has_any(tag, "class", &["toc", "contents", "tableofcontents"])
    {
        return true;
    }

    !nav_attr_has_any(
        tag,
        "role",
        &[
            "doc-pagelist",
            "pagelist",
            "page-list",
            "doc-index",
            "index",
            "doc-landmarks",
            "landmarks",
            "doc-loi",
            "loi",
            "doc-lot",
            "lot",
        ],
    ) && !nav_attr_has_any(
        tag,
        "aria-label",
        &[
            "pagelist",
            "page-list",
            "pages",
            "index",
            "landmarks",
            "listofillustrations",
            "listoftables",
        ],
    ) && !nav_attr_has_any(
        tag,
        "id",
        &[
            "pagelist",
            "page-list",
            "page_list",
            "pages",
            "index",
            "landmarks",
            "loi",
            "lot",
        ],
    ) && !nav_attr_has_any(
        tag,
        "class",
        &[
            "pagelist",
            "page-list",
            "page_list",
            "pages",
            "index",
            "landmarks",
            "loi",
            "lot",
        ],
    )
}

fn nav_attr_has_any(tag: &str, attr: &str, markers: &[&str]) -> bool {
    let Some(value) = attr_value(tag, attr) else {
        return false;
    };
    markers
        .iter()
        .any(|marker| ascii_contains_normalized(value, marker))
}

fn ascii_contains_normalized(value: &str, marker: &str) -> bool {
    let marker_len = marker
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .count();
    if marker_len == 0 {
        return false;
    }
    let mut matched = 0usize;
    for byte in value.bytes() {
        if !byte.is_ascii_alphanumeric() {
            continue;
        }
        let Some(expected) = normalized_marker_byte(marker, matched) else {
            return true;
        };
        if byte.eq_ignore_ascii_case(&expected) {
            matched += 1;
            if matched == marker_len {
                return true;
            }
        } else {
            let first = normalized_marker_byte(marker, 0).unwrap_or(expected);
            matched = usize::from(byte.eq_ignore_ascii_case(&first));
        }
    }
    false
}

fn normalized_marker_byte(marker: &str, index: usize) -> Option<u8> {
    marker
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .nth(index)
}

fn tag_is_hidden(tag: &str) -> bool {
    has_attribute(tag, "hidden") || tag_is_hidden_from_view(tag)
}

/// [`tag_is_hidden`] without the `style` attribute, for a caller that has
/// the element's whole style in hand.
fn tag_is_hidden_by_attribute(tag: &str) -> bool {
    has_attribute(tag, "hidden")
        || attr_value(tag, "aria-hidden").is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

/// Hidden by inline style or from assistive technology, leaving out the
/// `hidden` attribute. The navigation document reads only these: there
/// `hidden` keeps a list out of the content flow, and a reading system's own
/// table of contents still lists it.
fn tag_is_hidden_from_view(tag: &str) -> bool {
    style_hides(tag)
        || attr_value(tag, "aria-hidden")
            .map(|value| value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

/// Whether the inline `style` leaves the element hidden: the winning
/// `display` is `none`, or the winning `visibility` is `hidden` or
/// `collapse`. Each property's winner is its last valid `!important`
/// declaration, or else its last valid one, so `display: none; display:
/// block` shows the element and `display: none; display: foo` does not. The
/// `all` shorthand, the only other property that sets either, counts as a
/// declaration of both.
///
/// The declarations come from [`style_declarations`], which reads the
/// attribute as CSS Syntax does; the host test
/// `style_declarations_agree_with_cssparser` checks it against Servo's
/// tokenizer, and the cascade has its own tests.
fn style_hides(tag: &str) -> bool {
    let Some(style) = attr_value(tag, "style") else {
        return false;
    };
    let mut cascade = StyleCascade::default();
    style_declarations(style, |declaration| cascade.apply(&declaration));
    cascade.hides()
}

/// Every `display`, `visibility` and `all` declaration in a style attribute, in
/// order, read as CSS Syntax reads one: tokens, not text. So the words in a
/// `title` or `alt` declare nothing, and neither does a comment or a string;
/// names and keywords match case-insensitively and through escapes (`n\one`);
/// and a declaration CSS would drop (`display:` with no `:`) is dropped up to
/// its `;` outside any block.
fn style_declarations(style: &str, found: impl FnMut(StyleDeclaration)) {
    declarations_in(
        CssInput {
            rest: style,
            raw: false,
        },
        found,
    );
}

/// [`style_declarations`] for a declaration block of a stylesheet, where
/// `&` is only a character.
fn sheet_declarations(block: &str, found: impl FnMut(StyleDeclaration)) {
    declarations_in(
        CssInput {
            rest: block,
            raw: true,
        },
        found,
    );
}

fn declarations_in(input: CssInput<'_>, mut found: impl FnMut(StyleDeclaration)) {
    let mut tokens = CssTokens { input };
    loop {
        match tokens.next() {
            None => return,
            Some(CssToken::Space | CssToken::Semicolon | CssToken::Close('}')) => {}
            Some(CssToken::AtKeyword) => {
                // An at-rule ends at its `;` or after its `{}` block.
                loop {
                    match tokens.next() {
                        None | Some(CssToken::Semicolon) => break,
                        Some(CssToken::Open('{')) => {
                            tokens.skip_block('{');
                            break;
                        }
                        Some(CssToken::Open(open)) => {
                            tokens.skip_block(open);
                        }
                        Some(CssToken::Function(_)) => {
                            tokens.skip_block('(');
                        }
                        Some(_) => {}
                    }
                }
            }
            Some(CssToken::Ident(name)) => {
                if let Some(declaration) = tokens.declaration(name) {
                    found(declaration);
                }
            }
            Some(other) => tokens.drop_declaration(Some(other)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StyleProperty {
    Display,
    Visibility,
    /// Resets every property.
    All,
    TextAlign,
    FontStyle,
    FontWeight,
    TextIndent,
    WhiteSpace,
    Margin,
    MarginTop,
    MarginBottom,
}

impl StyleProperty {
    fn named(name: &str) -> Option<Self> {
        const NAMES: [(&str, StyleProperty); 11] = [
            ("display", StyleProperty::Display),
            ("visibility", StyleProperty::Visibility),
            ("all", StyleProperty::All),
            ("text-align", StyleProperty::TextAlign),
            ("font-style", StyleProperty::FontStyle),
            ("font-weight", StyleProperty::FontWeight),
            ("text-indent", StyleProperty::TextIndent),
            ("white-space", StyleProperty::WhiteSpace),
            ("margin", StyleProperty::Margin),
            ("margin-top", StyleProperty::MarginTop),
            ("margin-bottom", StyleProperty::MarginBottom),
        ];
        NAMES
            .iter()
            .find(|(known, _)| name.eq_ignore_ascii_case(known))
            .map(|(_, property)| *property)
    }

    fn is_margin(self) -> bool {
        matches!(self, Self::Margin | Self::MarginTop | Self::MarginBottom)
    }

    /// Whether the value is numbers or lengths, which the scan then keeps.
    fn takes_numbers(self) -> bool {
        self.is_margin() || matches!(self, Self::FontWeight | Self::TextIndent)
    }
}

/// The most numbers a value takes (`margin: 1em 0 2em 0`).
const STYLE_VALUE_NUMBERS: usize = 4;

/// A number or length in a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CssNumber {
    /// Thousandths, with any exponent applied before clamping to `i32`.
    milli: i32,
    unit: CssUnit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CssUnit {
    None,
    /// `em`, `rem` and `lh`: about a line each.
    Em,
    /// `ex` and `ch`: about half a line each.
    Ex,
    Px,
    Pt,
    Percent,
    Other,
    Unknown,
}

/// How much room a vertical margin leaves beside its element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CssMargin {
    /// Zero or less.
    None,
    /// About what sets one paragraph off from the next.
    Paragraph,
    /// A line and a half or more, which reads as a break between scenes.
    Scene,
}

impl CssNumber {
    /// Whether this number is a valid CSS length (either explicit unit or `0`).
    fn is_valid_length(self) -> bool {
        match self.unit {
            CssUnit::None => self.milli == 0,
            CssUnit::Unknown => false,
            _ => true,
        }
    }

    /// The room a margin this long leaves. A length in a unit not read
    /// here is a paragraph's.
    fn margin(self) -> CssMargin {
        let scene = match self.unit {
            CssUnit::Em => 1_500,
            CssUnit::Ex => 3_000,
            CssUnit::Px => 20_000,
            CssUnit::Pt => 15_000,
            CssUnit::Percent => 4_000,
            CssUnit::None | CssUnit::Other | CssUnit::Unknown => i32::MAX,
        };
        if self.milli <= 0 {
            CssMargin::None
        } else if self.milli >= scene {
            CssMargin::Scene
        } else {
            CssMargin::Paragraph
        }
    }
}

/// The most keywords a `display` value takes (`inline flow-root list-item`).
const STYLE_VALUE_WORDS: usize = 3;

/// A declaration's value, as far as the cascade needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum StyleValue {
    /// One to [`STYLE_VALUE_WORDS`] identifiers, ASCII-lowercased.
    Keywords(heapless::Vec<heapless::String<STYLE_WORD_BYTES>, STYLE_VALUE_WORDS>),
    /// Holds a substitution function (`var()`, `env()`, `attr()`, `if()`),
    /// so CSS accepts it when parsing and decides it only once substituted.
    Substituted,
    /// One to [`STYLE_VALUE_NUMBERS`] numbers or lengths, for a property
    /// that takes them. A margin's `auto` is a zero here.
    Numbers(heapless::Vec<CssNumber, STYLE_VALUE_NUMBERS>),
    /// Anything else, which no property read here takes.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StyleDeclaration {
    property: StyleProperty,
    value: StyleValue,
    important: bool,
}

fn css_is_substitution(name: &str) -> bool {
    ["var", "env", "attr", "if"]
        .iter()
        .any(|function| name.eq_ignore_ascii_case(function))
}

fn css_wide_keyword(word: &str) -> bool {
    matches!(
        word,
        "initial" | "inherit" | "unset" | "revert" | "revert-layer"
    )
}

/// Whether a `display` value hides, or `None` when CSS Display 3 does not
/// accept it, so the declaration is dropped. Keywords are lowercase.
fn display_hides(words: &[heapless::String<STYLE_WORD_BYTES>]) -> Option<bool> {
    const OUTSIDE: [&str; 3] = ["block", "inline", "run-in"];
    const INSIDE: [&str; 6] = ["flow", "flow-root", "table", "flex", "grid", "ruby"];
    const ALONE: [&str; 18] = [
        "contents",
        "list-item",
        "inline-block",
        "inline-table",
        "inline-flex",
        "inline-grid",
        "table-row-group",
        "table-header-group",
        "table-footer-group",
        "table-row",
        "table-cell",
        "table-column-group",
        "table-column",
        "table-caption",
        "ruby-base",
        "ruby-text",
        "ruby-base-container",
        "ruby-text-container",
    ];
    if let [word] = words {
        let word = word.as_str();
        if word == "none" {
            return Some(true);
        }
        let valid = css_wide_keyword(word)
            || word == "math"
            || ALONE.contains(&word)
            || OUTSIDE.contains(&word)
            || INSIDE.contains(&word);
        return valid.then_some(false);
    }
    // `<display-outside> || <display-inside>`, or `<display-outside>? &&
    // [ flow | flow-root ]? && list-item`: each part once, in any order.
    let (mut outside, mut inside, mut list_item, mut list_inside) = (0, 0, 0, true);
    for word in words {
        let word = word.as_str();
        if OUTSIDE.contains(&word) {
            outside += 1;
        } else if INSIDE.contains(&word) {
            inside += 1;
            list_inside &= matches!(word, "flow" | "flow-root");
        } else if word == "list-item" {
            list_item += 1;
        } else {
            return None;
        }
    }
    let valid = if list_item == 1 {
        outside <= 1 && inside <= 1 && list_inside
    } else {
        list_item == 0 && outside == 1 && inside == 1
    };
    valid.then_some(false)
}

/// Whether an `all` value hides, or `None` when CSS does not accept it. It
/// takes only a CSS-wide keyword, and each leaves `display` and `visibility`
/// showing the element: `initial` and `unset` give `inline` and `visible`,
/// Whether a `visibility` value hides (`Some(true)`), shows (`Some(false)`),
/// inherits/resets (`None`), or outer `None` when CSS does not accept it.
fn visibility_value(words: &[heapless::String<STYLE_WORD_BYTES>]) -> Option<Option<bool>> {
    let [word] = words else {
        return None;
    };
    match word.as_str() {
        "hidden" | "collapse" => Some(Some(true)),
        "visible" | "initial" => Some(Some(false)),
        word => css_wide_keyword(word).then_some(None),
    }
}

/// One property's winners so far: the value of its last valid declaration,
/// and the same for its last valid `!important` one.
#[derive(Clone, Copy)]
struct Winner<T> {
    normal: Option<T>,
    important: Option<T>,
}

impl<T> Default for Winner<T> {
    fn default() -> Self {
        Self {
            normal: None,
            important: None,
        }
    }
}

impl<T: Copy> Winner<T> {
    fn set(&mut self, important: bool, value: T) {
        if important {
            self.important = Some(value);
        } else {
            self.normal = Some(value);
        }
    }

    fn get(self) -> Option<T> {
        self.important.or(self.normal)
    }

    fn settled(self) -> Option<(T, bool)> {
        self.important
            .map(|value| (value, true))
            .or_else(|| self.normal.map(|value| (value, false)))
    }
}

/// How an element's text keeps the white space of its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CssWhiteSpace {
    /// Runs of white space collapse and lines wrap.
    Normal,
    /// Line breaks and spaces are kept (`pre`, `pre-wrap`, `break-spaces`).
    Pre,
    /// Line breaks are kept and spaces collapse (`pre-line`).
    PreLine,
}

/// The declarations of one block, settled property by property. A winner of
/// `Some(None)` is a declaration CSS keeps whose value this reader cannot
/// know (a CSS-wide keyword, or a substitution): it unsets the property.
#[derive(Default)]
struct StyleCascade {
    display: Winner<bool>,
    visibility: Winner<Option<bool>>,
    align: Winner<Option<TextAlign>>,
    italic: Winner<Option<bool>>,
    bold: Winner<Option<bool>>,
    unindented: Winner<Option<bool>>,
    white_space: Winner<Option<CssWhiteSpace>>,
    margin_before: Winner<Option<CssMargin>>,
    margin_after: Winner<Option<CssMargin>>,
}

/// A one-keyword value: `known` maps the keyword, and a CSS-wide keyword is
/// kept as unknown. `None` when CSS drops the declaration.
fn keyword_value<T>(
    words: &[heapless::String<STYLE_WORD_BYTES>],
    known: impl Fn(&str) -> Option<T>,
) -> Option<Option<T>> {
    let [word] = words else {
        return None;
    };
    match known(word.as_str()) {
        Some(value) => Some(Some(value)),
        None => css_wide_keyword(word).then_some(None),
    }
}

fn text_align_keyword(word: &str) -> Option<TextAlign> {
    match word {
        "left" | "start" => Some(TextAlign::Left),
        "right" | "end" => Some(TextAlign::Right),
        "center" => Some(TextAlign::Center),
        "justify" => Some(TextAlign::Justify),
        _ => None,
    }
}

fn font_style_keyword(word: &str) -> Option<bool> {
    match word {
        "italic" | "oblique" => Some(true),
        "normal" => Some(false),
        _ => None,
    }
}

fn font_weight_keyword(word: &str) -> Option<bool> {
    match word {
        "bold" | "bolder" => Some(true),
        "normal" | "lighter" => Some(false),
        _ => None,
    }
}

fn white_space_keyword(word: &str) -> Option<CssWhiteSpace> {
    match word {
        "normal" | "nowrap" => Some(CssWhiteSpace::Normal),
        "pre" | "pre-wrap" | "break-spaces" => Some(CssWhiteSpace::Pre),
        "pre-line" => Some(CssWhiteSpace::PreLine),
        _ => None,
    }
}

/// A declaration's value: unknown when it holds a substitution, which CSS
/// keeps and resolves later, and else what `read` makes of it.
fn declared<T>(substituted: bool, read: impl FnOnce() -> Option<Option<T>>) -> Option<Option<T>> {
    if substituted {
        Some(None)
    } else {
        read()
    }
}

impl StyleCascade {
    fn apply(&mut self, declaration: &StyleDeclaration) {
        let important = declaration.important;
        let words = match &declaration.value {
            StyleValue::Keywords(words) => words.as_slice(),
            _ => &[],
        };
        let numbers = match &declaration.value {
            StyleValue::Numbers(numbers) => numbers.as_slice(),
            _ => &[],
        };
        let substituted = declaration.value == StyleValue::Substituted;
        // A CSS-wide keyword alone, which every property takes.
        let wide = || keyword_value::<bool>(words, |_| None);
        match declaration.property {
            // An unknown `display` or `visibility` shows the element, the
            // safer guess: hiding would drop text a reader may need.
            StyleProperty::Display => {
                if let Some(hides) = declared(substituted, || display_hides(words).map(Some)) {
                    self.display.set(important, hides.unwrap_or(false));
                }
            }
            StyleProperty::Visibility => {
                if let Some(vis) = declared(substituted, || visibility_value(words)) {
                    self.visibility.set(important, vis);
                }
            }
            StyleProperty::All => {
                if let Some(vis) = declared(substituted, || {
                    let [word] = words else {
                        return None;
                    };
                    if word.as_str() == "initial" {
                        Some(Some(false))
                    } else {
                        css_wide_keyword(word).then_some(None)
                    }
                }) {
                    self.display.set(important, false);
                    self.visibility.set(important, vis);
                    self.align.set(important, None);
                    self.italic.set(important, None);
                    self.bold.set(important, None);
                    self.unindented.set(important, None);
                    self.white_space.set(important, None);
                    self.margin_before.set(important, None);
                    self.margin_after.set(important, None);
                }
            }
            StyleProperty::TextAlign => {
                let align = declared(substituted, || keyword_value(words, text_align_keyword));
                if let Some(align) = align {
                    self.align.set(important, align);
                }
            }
            StyleProperty::FontStyle => {
                let italic = declared(substituted, || keyword_value(words, font_style_keyword));
                if let Some(italic) = italic {
                    self.italic.set(important, italic);
                }
            }
            StyleProperty::FontWeight => {
                let bold = declared(substituted, || match numbers {
                    // A weight is a plain number from 1 to 1000.
                    [weight] => (weight.unit == CssUnit::None
                        && (1_000..=1_000_000).contains(&weight.milli))
                    .then_some(Some(weight.milli >= 600_000)),
                    _ => keyword_value(words, font_weight_keyword),
                });
                if let Some(bold) = bold {
                    self.bold.set(important, bold);
                }
            }
            StyleProperty::TextIndent => {
                let unindented = declared(substituted, || match numbers {
                    // A hanging first line is nearer to none than to the
                    // reader's own indent.
                    [indent] if indent.is_valid_length() => Some(Some(indent.milli <= 0)),
                    _ => wide(),
                });
                if let Some(unindented) = unindented {
                    self.unindented.set(important, unindented);
                }
            }
            StyleProperty::WhiteSpace => {
                let space = declared(substituted, || keyword_value(words, white_space_keyword));
                if let Some(space) = space {
                    self.white_space.set(important, space);
                }
            }
            StyleProperty::MarginTop | StyleProperty::MarginBottom => {
                let gap = declared(substituted, || match numbers {
                    [margin] if margin.is_valid_length() => Some(Some(margin.margin())),
                    _ => keyword_value(words, |_| None),
                });
                if let Some(gap) = gap {
                    if declaration.property == StyleProperty::MarginTop {
                        self.margin_before.set(important, gap);
                    } else {
                        self.margin_after.set(important, gap);
                    }
                }
            }
            StyleProperty::Margin => {
                // Top, then right, bottom and left, each defaulting to the
                // side across from it.
                let sides = declared(substituted, || match numbers {
                    [all] | [all, _] if numbers.iter().all(|n| n.is_valid_length()) => {
                        Some(Some((*all, *all)))
                    }
                    [top, _, bottom] | [top, _, bottom, _]
                        if numbers.iter().all(|n| n.is_valid_length()) =>
                    {
                        Some(Some((*top, *bottom)))
                    }
                    _ => keyword_value(words, |_| None),
                });
                if let Some(sides) = sides {
                    self.margin_before
                        .set(important, sides.map(|(top, _)| top.margin()));
                    self.margin_after
                        .set(important, sides.map(|(_, bottom)| bottom.margin()));
                }
            }
        }
    }

    fn hides(&self) -> bool {
        self.display.get().unwrap_or(false) || self.visibility.get().flatten().unwrap_or(false)
    }
}

/// A declaration value as it streams in: its keywords, whether anything else
/// or a substitution turned up, and how much of a trailing `! important` has
/// been seen. CSS takes the priority only from the value's last two tokens.
#[derive(Default)]
struct StyleValueScan {
    words: heapless::Vec<heapless::String<STYLE_WORD_BYTES>, STYLE_VALUE_WORDS>,
    numbers: heapless::Vec<CssNumber, STYLE_VALUE_NUMBERS>,
    other: bool,
    substituted: bool,
    /// 1 after a `!`, 2 after `! important`.
    priority: u8,
    /// The value is a margin's, where `auto` is a length of zero.
    margin: bool,
}

impl StyleValueScan {
    /// A token after a `!` or `! important` shows they were not the value's
    /// last two, so they are part of the value.
    fn settle_priority(&mut self) {
        if self.priority != 0 {
            self.other = true;
            self.priority = 0;
        }
    }

    fn bang(&mut self) {
        self.settle_priority();
        self.priority = 1;
    }

    fn ident(&mut self, word: CssWord) {
        if self.priority == 1
            && word
                .as_deref()
                .is_some_and(|word| word.eq_ignore_ascii_case("important"))
        {
            self.priority = 2;
            return;
        }
        self.settle_priority();
        let Some(word) = word else {
            self.other = true;
            return;
        };
        if self.margin && word.eq_ignore_ascii_case("auto") {
            self.push_number(CssNumber {
                milli: 0,
                unit: CssUnit::None,
            });
            return;
        }
        let mut lower = heapless::String::new();
        for ch in word.chars() {
            // Same capacity, and lowercasing ASCII keeps every length.
            let _ = lower.push(ch.to_ascii_lowercase());
        }
        if self.words.push(lower).is_err() {
            self.other = true;
        }
    }

    fn other(&mut self) {
        self.settle_priority();
        self.other = true;
    }

    fn number(&mut self, number: CssNumber) {
        self.settle_priority();
        self.push_number(number);
    }

    fn push_number(&mut self, number: CssNumber) {
        if self.numbers.push(number).is_err() {
            self.other = true;
        }
    }

    fn finish(mut self, property: StyleProperty) -> StyleDeclaration {
        let important = self.priority == 2;
        if self.priority == 1 {
            self.other = true;
        }
        let value = if self.substituted {
            StyleValue::Substituted
        } else if self.other || (self.words.is_empty() == self.numbers.is_empty()) {
            StyleValue::Other
        } else if self.words.is_empty() {
            if property.takes_numbers() {
                StyleValue::Numbers(self.numbers)
            } else {
                StyleValue::Other
            }
        } else {
            StyleValue::Keywords(self.words)
        };
        StyleDeclaration {
            property,
            value,
            important,
        }
    }
}

/// The longest name or keyword the cascade compares (`ruby-text-container`),
/// with room to spare. A longer identifier only has to fail to match.
const STYLE_WORD_BYTES: usize = 24;
/// How deeply nested `(`, `[` and `{` blocks are followed inside a style.
/// Past it the rest of the attribute is consumed as one block.
const STYLE_BLOCK_DEPTH: usize = 32;

/// An identifier, decoded; `None` when it outgrew [`STYLE_WORD_BYTES`].
type CssWord = Option<heapless::String<STYLE_WORD_BYTES>>;

/// The tokens [`style_declarations`] tells apart. Everything else (numbers,
/// hashes, strings, URLs, other delimiters) is `Other`: no keyword is spelled
/// with it.
enum CssToken {
    Ident(CssWord),
    /// A function's name and its `(`, which opens a block.
    Function(CssWord),
    AtKeyword,
    Space,
    Colon,
    Semicolon,
    Bang,
    Number(CssNumber),
    /// `(`, `[` or `{`.
    Open(char),
    Close(char),
    Other,
}

/// A style attribute's characters as CSS sees them: entities decoded (the raw
/// attribute writes a quote inside `style="..."` as `&quot;`, the same rule
/// [`decode_html_entity`] applies to text), then CSS input preprocessing
/// (`\r\n`, `\r` and form feed become `\n`; NUL becomes U+FFFD).
#[derive(Clone)]
struct CssInput<'a> {
    rest: &'a str,
    /// The text of a stylesheet, where an entity is not decoded.
    raw: bool,
}

impl CssInput<'_> {
    fn decoded(&mut self) -> Option<char> {
        // `next_css_char` keeps `&nbsp;`, `&ensp;`, `&emsp;` and `&thinsp;` as
        // their Unicode characters instead of collapsing them into CSS whitespace.
        let (ch, advance) = if self.raw {
            let ch = self.rest.chars().next()?;
            (ch, ch.len_utf8())
        } else {
            next_css_char(self.rest)?
        };
        self.rest = &self.rest[advance..];
        Some(ch)
    }

    fn peek(&self) -> Option<char> {
        self.clone().next()
    }

    fn peek2(&self) -> (Option<char>, Option<char>) {
        let mut ahead = self.clone();
        (ahead.next(), ahead.next())
    }
}

impl Iterator for CssInput<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        Some(match self.decoded()? {
            '\r' => {
                let mut ahead = self.clone();
                if ahead.decoded() == Some('\n') {
                    *self = ahead;
                }
                '\n'
            }
            '\x0c' => '\n',
            '\0' => '\u{fffd}',
            ch => ch,
        })
    }
}

fn css_is_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n')
}

fn css_name_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || !ch.is_ascii()
}

fn css_name_char(ch: char) -> bool {
    css_name_start(ch) || ch.is_ascii_digit() || ch == '-'
}

/// A `\` and what follows it make an escape unless a newline follows.
fn css_valid_escape(first: Option<char>, second: Option<char>) -> bool {
    first == Some('\\') && second != Some('\n')
}

/// Whether these three characters would start an identifier.
fn css_starts_ident(first: Option<char>, second: Option<char>, third: Option<char>) -> bool {
    match first {
        Some('-') => {
            second.is_some_and(|ch| css_name_start(ch) || ch == '-')
                || css_valid_escape(second, third)
        }
        Some('\\') => css_valid_escape(first, second),
        Some(ch) => css_name_start(ch),
        None => false,
    }
}

struct CssTokens<'a> {
    input: CssInput<'a>,
}

impl CssTokens<'_> {
    fn next(&mut self) -> Option<CssToken> {
        let ch = self.input.next()?;
        Some(match ch {
            ch if css_is_space(ch) => {
                while self.input.peek().is_some_and(css_is_space) {
                    self.input.next();
                }
                CssToken::Space
            }
            '/' if self.input.peek() == Some('*') => {
                self.input.next();
                // CSS ends an unclosed comment at the end of the input.
                let mut star = false;
                for ch in self.input.by_ref() {
                    if star && ch == '/' {
                        break;
                    }
                    star = ch == '*';
                }
                CssToken::Space
            }
            '"' | '\'' => {
                self.string(ch);
                CssToken::Other
            }
            ';' => CssToken::Semicolon,
            ':' => CssToken::Colon,
            '!' => CssToken::Bang,
            '(' | '[' | '{' => CssToken::Open(ch),
            ')' | ']' | '}' => CssToken::Close(ch),
            '@' => {
                let (second, third) = self.input.peek2();
                let fourth = self.input.clone().nth(2);
                if css_starts_ident(second, third, fourth) {
                    self.name(None);
                    CssToken::AtKeyword
                } else {
                    CssToken::Other
                }
            }
            '#' => {
                // A hash token takes the name after it, so `#var(` is no
                // function.
                let (second, third) = self.input.peek2();
                if second.is_some_and(css_name_char) || css_valid_escape(second, third) {
                    self.name(None);
                }
                CssToken::Other
            }
            ch if ch.is_ascii_digit() => CssToken::Number(self.number(ch)),
            '+' | '-' | '.' if self.starts_number(ch) => CssToken::Number(self.number(ch)),
            ch => {
                let (second, third) = self.input.peek2();
                if css_starts_ident(Some(ch), second, third) {
                    self.ident(ch)
                } else {
                    CssToken::Other
                }
            }
        })
    }

    fn starts_number(&self, first: char) -> bool {
        let (second, third) = self.input.peek2();
        let digit = |ch: Option<char>| ch.is_some_and(|ch| ch.is_ascii_digit());
        match first {
            '+' | '-' => digit(second) || (second == Some('.') && digit(third)),
            _ => digit(second),
        }
    }

    /// An escape's character, the `\` already consumed.
    fn escape(&mut self) -> char {
        let Some(first) = self.input.next() else {
            return '\u{fffd}';
        };
        let Some(mut value) = first.to_digit(16) else {
            return first;
        };
        for _ in 1..6 {
            match self.input.peek().and_then(|ch| ch.to_digit(16)) {
                Some(digit) => {
                    self.input.next();
                    value = value * 16 + digit;
                }
                None => break,
            }
        }
        if self.input.peek().is_some_and(css_is_space) {
            self.input.next();
        }
        match char::from_u32(value) {
            Some('\0') | None => '\u{fffd}',
            Some(ch) => ch,
        }
    }

    /// The rest of a name after `first`, decoded into `word` when given.
    fn name(&mut self, mut word: Option<&mut CssWord>) {
        loop {
            let (next, after) = self.input.peek2();
            let ch = match next {
                Some(ch) if css_name_char(ch) => {
                    self.input.next();
                    ch
                }
                Some('\\') if css_valid_escape(next, after) => {
                    self.input.next();
                    self.escape()
                }
                _ => return,
            };
            if let Some(word) = word.as_deref_mut() {
                if word.as_mut().is_some_and(|text| text.push(ch).is_err()) {
                    *word = None;
                }
            }
        }
    }

    fn ident(&mut self, first: char) -> CssToken {
        let first = if first == '\\' { self.escape() } else { first };
        let mut word: CssWord = Some(heapless::String::new());
        if word.as_mut().is_some_and(|text| text.push(first).is_err()) {
            word = None;
        }
        self.name(Some(&mut word));
        if self.input.peek() != Some('(') {
            return CssToken::Ident(word);
        }
        self.input.next();
        let is_url = word
            .as_ref()
            .is_some_and(|text| text.eq_ignore_ascii_case("url"));
        let mut ahead = self.input.clone();
        while ahead.peek().is_some_and(css_is_space) {
            ahead.next();
        }
        if is_url && !matches!(ahead.peek(), Some('"' | '\'')) {
            self.input = ahead;
            self.url();
            CssToken::Other
        } else {
            CssToken::Function(word)
        }
    }

    /// The rest of a string, the opening quote consumed. A newline ends a
    /// bad string and stays for the next token, as in CSS.
    fn string(&mut self, quote: char) {
        loop {
            match self.input.peek() {
                None => return,
                Some('\n') => return,
                Some(ch) => {
                    self.input.next();
                    if ch == quote {
                        return;
                    }
                    if ch == '\\' {
                        match self.input.peek() {
                            None => return,
                            Some('\n') => {
                                self.input.next();
                            }
                            Some(_) => {
                                self.escape();
                            }
                        }
                    }
                }
            }
        }
    }

    /// The rest of an unquoted `url(...)`, whose body is literal: a `/*` or
    /// `;` inside it is part of the URL.
    fn url(&mut self) {
        loop {
            let (next, after) = self.input.peek2();
            let Some(ch) = next else {
                return;
            };
            self.input.next();
            match ch {
                ')' => return,
                ch if css_is_space(ch) => {
                    while self.input.peek().is_some_and(css_is_space) {
                        self.input.next();
                    }
                    if matches!(self.input.peek(), None | Some(')')) {
                        self.input.next();
                        return;
                    }
                    return self.bad_url();
                }
                '\\' if css_valid_escape(next, after) => {
                    self.escape();
                }
                '"' | '\'' | '(' | '\\' => return self.bad_url(),
                ch if ch <= '\x08' || ch == '\x0b' || ('\x0e'..='\x1f').contains(&ch) => {
                    return self.bad_url()
                }
                '\x7f' => return self.bad_url(),
                _ => {}
            }
        }
    }

    fn bad_url(&mut self) {
        loop {
            let (next, after) = self.input.peek2();
            let Some(ch) = next else {
                return;
            };
            self.input.next();
            if ch == ')' {
                return;
            }
            if css_valid_escape(next, after) {
                self.escape();
            }
        }
    }

    /// The rest of a number whose first character, `first`, is consumed:
    /// its value in thousandths and its unit.
    fn number(&mut self, first: char) -> CssNumber {
        const MAX_SIG_DIGITS: u8 = 18;
        let negative = first == '-';
        let mut mantissa = 0u64;
        let mut sig_digits = 0u8;
        let mut dec_exp = 0i32;
        let mut in_fraction = first == '.';
        if let Some(digit) = first.to_digit(10) {
            if digit != 0 {
                mantissa = u64::from(digit);
                sig_digits = 1;
            }
        }
        loop {
            match self.input.peek2() {
                (Some(ch), _) if ch.is_ascii_digit() => {
                    let digit = ch.to_digit(10).unwrap_or(0);
                    if !in_fraction {
                        if sig_digits == 0 {
                            if digit != 0 {
                                mantissa = u64::from(digit);
                                sig_digits = 1;
                            }
                        } else if sig_digits < MAX_SIG_DIGITS {
                            mantissa = mantissa * 10 + u64::from(digit);
                            sig_digits += 1;
                        } else {
                            dec_exp = dec_exp.saturating_add(1);
                        }
                    } else if sig_digits == 0 {
                        dec_exp = dec_exp.saturating_sub(1);
                        if digit != 0 {
                            mantissa = u64::from(digit);
                            sig_digits = 1;
                        }
                    } else if sig_digits < MAX_SIG_DIGITS {
                        mantissa = mantissa * 10 + u64::from(digit);
                        sig_digits += 1;
                        dec_exp = dec_exp.saturating_sub(1);
                    }
                }
                (Some('.'), Some(ch)) if !in_fraction && ch.is_ascii_digit() => {
                    in_fraction = true;
                }
                _ => break,
            }
            self.input.next();
        }
        let mut exponent = false;
        let mut exp_neg = false;
        let mut exp_val = 0i32;
        let mut ahead = self.input.clone();
        if matches!(ahead.next(), Some('e' | 'E')) {
            let (sign, digit) = ahead.peek2();
            exponent = match sign {
                Some('+' | '-') => digit.is_some_and(|ch| ch.is_ascii_digit()),
                Some(ch) => ch.is_ascii_digit(),
                None => false,
            };
            if exponent {
                exp_neg = sign == Some('-');
                if matches!(sign, Some('+' | '-')) {
                    ahead.next();
                }
                self.input = ahead;
                while let Some(ch) = self.input.peek().filter(|ch| ch.is_ascii_digit()) {
                    exp_val = exp_val
                        .saturating_mul(10)
                        .saturating_add(ch.to_digit(10).unwrap_or(0) as i32);
                    self.input.next();
                }
            }
        }
        let milli = if mantissa == 0 {
            0
        } else {
            let signed_exp = if exponent {
                if exp_neg {
                    exp_val.saturating_neg()
                } else {
                    exp_val
                }
            } else {
                0
            };
            let milli_exp = dec_exp.saturating_add(signed_exp).saturating_add(3);
            let mag = if milli_exp >= 0 {
                if milli_exp > 10 {
                    u64::MAX
                } else {
                    let mut scaled = mantissa;
                    for _ in 0..milli_exp {
                        scaled = scaled.saturating_mul(10);
                    }
                    scaled
                }
            } else {
                let shift = milli_exp.saturating_neg();
                if shift >= 20 {
                    1
                } else {
                    let mut scaled = mantissa;
                    for _ in 0..shift {
                        scaled /= 10;
                    }
                    scaled.max(1)
                }
            };
            if negative {
                let capped = mag.min(i64::from(i32::MAX) as u64 + 1);
                -(capped as i64) as i32
            } else {
                mag.min(i32::MAX as u64) as i32
            }
        };
        let (first, second) = self.input.peek2();
        let third = self.input.clone().nth(2);
        let mut unit = if css_starts_ident(first, second, third) {
            let mut word: CssWord = Some(heapless::String::new());
            self.name(Some(&mut word));
            let named = |names: &[&str]| {
                word.as_deref()
                    .is_some_and(|word| names.iter().any(|name| word.eq_ignore_ascii_case(name)))
            };
            if named(&["em", "rem", "lh"]) {
                CssUnit::Em
            } else if named(&["ex", "ch"]) {
                CssUnit::Ex
            } else if named(&["px"]) {
                CssUnit::Px
            } else if named(&["pt"]) {
                CssUnit::Pt
            } else if named(&[
                "cm", "mm", "q", "in", "pc", "ic", "cap", "rlh", "rex", "rch", "ric", "rcap", "vw",
                "vh", "vi", "vb", "vmin", "vmax", "svw", "svh", "svi", "svb", "svmin", "svmax",
                "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb", "dvmin",
                "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax",
            ]) {
                CssUnit::Other
            } else {
                CssUnit::Unknown
            }
        } else if first == Some('%') {
            self.input.next();
            CssUnit::Percent
        } else {
            CssUnit::None
        };
        if exponent {
            unit = match unit {
                CssUnit::None if milli == 0 => CssUnit::None,
                CssUnit::None | CssUnit::Unknown => CssUnit::Unknown,
                other => other,
            };
        }
        CssNumber { milli, unit }
    }

    fn next_non_space(&mut self) -> Option<CssToken> {
        loop {
            match self.next() {
                Some(CssToken::Space) => {}
                token => return token,
            }
        }
    }

    /// The rest of a block opened by `open`, nested blocks included: whether
    /// it holds a substitution function. A close of another kind is only a
    /// token inside it.
    fn skip_block(&mut self, open: char) -> bool {
        let mut stack = heapless::Vec::<char, STYLE_BLOCK_DEPTH>::new();
        let _ = stack.push(open);
        let mut substituted = false;
        while let Some(token) = self.next() {
            let close = match token {
                CssToken::Function(name) => {
                    substituted |= name.as_deref().is_some_and(css_is_substitution);
                    if stack.push('(').is_err() {
                        while self.next().is_some() {}
                        return substituted;
                    }
                    continue;
                }
                CssToken::Open(open) => {
                    if stack.push(open).is_err() {
                        while self.next().is_some() {}
                        return substituted;
                    }
                    continue;
                }
                CssToken::Close(close) => close,
                _ => continue,
            };
            let opens = match close {
                ')' => '(',
                ']' => '[',
                _ => '{',
            };
            if stack.last() == Some(&opens) {
                stack.pop();
                if stack.is_empty() {
                    return substituted;
                }
            }
        }
        substituted
    }

    /// Drop the declaration `token` is part of, through its `;` outside any
    /// block.
    fn drop_declaration(&mut self, mut token: Option<CssToken>) {
        loop {
            match token {
                None | Some(CssToken::Semicolon) => return,
                Some(CssToken::Open(open)) => {
                    self.skip_block(open);
                }
                Some(CssToken::Function(_)) => {
                    self.skip_block('(');
                }
                Some(_) => {}
            }
            token = self.next();
        }
    }

    /// The rest of a declaration named `name`, consumed through its `;`: the
    /// declaration, when it is of a [`StyleProperty`] and CSS keeps it.
    fn declaration(&mut self, name: CssWord) -> Option<StyleDeclaration> {
        let Some(property) = name.as_deref().and_then(StyleProperty::named) else {
            self.drop_declaration(Some(CssToken::Other));
            return None;
        };
        let token = self.next_non_space();
        if !matches!(token, Some(CssToken::Colon)) {
            self.drop_declaration(token);
            return None;
        }
        let mut value = StyleValueScan {
            margin: property.is_margin(),
            ..StyleValueScan::default()
        };
        loop {
            match self.next_non_space() {
                None | Some(CssToken::Semicolon) => return Some(value.finish(property)),
                Some(CssToken::Bang) => value.bang(),
                Some(CssToken::Number(number)) => value.number(number),
                Some(CssToken::Ident(word)) => value.ident(word),
                Some(CssToken::Function(name)) => {
                    value.other();
                    value.substituted |= name.as_deref().is_some_and(css_is_substitution);
                    value.substituted |= self.skip_block('(');
                }
                Some(CssToken::Open(open)) => {
                    value.other();
                    value.substituted |= self.skip_block(open);
                }
                Some(_) => value.other(),
            }
        }
    }
}

/// Whether the tag carries an attribute named `name`, bare or with any
/// value. Walks the attributes, so the word inside a value (`alt="the hidden
/// door"`, `title="hidden gems"`) is not taken for one.
fn has_attribute(tag: &str, name: &str) -> bool {
    let bytes = tag.as_bytes();
    let mut at = 0;
    // Past the element name.
    while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
        at += 1;
    }
    loop {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        if at >= bytes.len() {
            return false;
        }
        let start = at;
        while at < bytes.len() && is_attr_name_byte(bytes[at]) {
            at += 1;
        }
        if at == start {
            // Not an attribute name: step over the byte and go on.
            at += 1;
            continue;
        }
        let found = bytes[start..at].eq_ignore_ascii_case(name.as_bytes());
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if at < bytes.len() && bytes[at] == b'=' {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            if at < bytes.len() && (bytes[at] == b'"' || bytes[at] == b'\'') {
                let quote = bytes[at];
                at += 1;
                while at < bytes.len() && bytes[at] != quote {
                    at += 1;
                }
                at += 1;
            } else {
                while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
                    at += 1;
                }
            }
        }
        if found {
            return true;
        }
    }
}

/// Returns the prefix of an overflowing start tag containing only complete
/// attributes, stopping before any attribute cut off at the buffer boundary.
fn complete_tag_prefix(tag: &str) -> &str {
    let bytes = tag.as_bytes();
    let mut at = 0usize;
    while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'/' {
        at += 1;
    }
    let mut complete_end = at;
    while at < bytes.len() {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        if at >= bytes.len() {
            break;
        }
        let start = at;
        while at < bytes.len() && is_attr_name_byte(bytes[at]) {
            at += 1;
        }
        if at == start {
            at += 1;
            continue;
        }
        if at >= bytes.len() {
            break;
        }
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if at < bytes.len() && bytes[at] == b'=' {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            if at >= bytes.len() {
                break;
            }
            if bytes[at] == b'"' || bytes[at] == b'\'' {
                let quote = bytes[at];
                at += 1;
                while at < bytes.len() && bytes[at] != quote {
                    at += 1;
                }
                if at >= bytes.len() {
                    break;
                }
                at += 1;
            } else {
                while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
                    at += 1;
                }
                if at >= bytes.len() {
                    break;
                }
            }
        }
        complete_end = at;
    }
    &tag[..complete_end]
}

fn tag_is_pagebreak(tag: &str) -> bool {
    tag_contains_class_word(tag, "pagebreak")
        || tag_contains_class_word(tag, "pagenum")
        || attr_value(tag, "role")
            .map(|value| value.eq_ignore_ascii_case("doc-pagebreak"))
            .unwrap_or(false)
        || attr_value(tag, "epub:type")
            .map(|value| {
                value
                    .split_ascii_whitespace()
                    .any(|word| word.eq_ignore_ascii_case("pagebreak"))
            })
            .unwrap_or(false)
}

/// Where an svg `<image>` points: `href` (SVG 2) or `xlink:href` (SVG 1.1,
/// what EPUB 2 covers use). An empty value counts as none.
fn svg_image_href(tag: &str) -> Option<&str> {
    attr_value(tag, "href")
        .or_else(|| attr_value(tag, "xlink:href"))
        .filter(|href| !href.trim().is_empty())
}

/// `<figure>` and `<figcaption>`: blocks for a sink that keeps images in
/// their lines, so a figure's caption is never its image's paragraph text.
/// A sink that does not has always seen them as inline, and still does.
fn tag_is_figure(tag: &str) -> bool {
    tag_name_is(tag, "figure") || tag_name_is(tag, "figcaption")
}

/// A block start tag that floats its block left: Project Gutenberg's
/// `figleft`, or an inline `float: left`.
fn tag_floats_left(tag: &str) -> bool {
    tag_contains_class_word(tag, "figleft") || tag_contains_style_value(tag, "float", "left")
}

fn tag_is_void(tag: &str) -> bool {
    tag.trim_end().ends_with('/')
        || tag_name_is(tag, "br")
        || tag_name_is(tag, "hr")
        || tag_name_is(tag, "img")
        || tag_name_is(tag, "meta")
        || tag_name_is(tag, "link")
        || tag_name_is(tag, "input")
}

fn tag_is_italic(tag: &str) -> bool {
    tag_name_is(tag, "em")
        || tag_name_is(tag, "i")
        || tag_name_is(tag, "cite")
        || tag_name_is(tag, "code")
        || tag_name_is(tag, "tt")
        || tag_name_is(tag, "kbd")
        || tag_name_is(tag, "samp")
}

/// Feeds the text of a `<style>` element outside a CDATA section, where an
/// entity stands for its character: a serializer may write `>` as `&gt;`.
fn feed_style_text(css: &mut CssRules<'_>, text: &str) {
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        css.feed(&rest.as_bytes()[..amp]);
        let tail = &rest[amp..];
        match next_css_char(tail) {
            Some((ch, advance)) if advance > 1 => {
                css.feed(ch.encode_utf8(&mut [0; 4]).as_bytes());
                rest = &tail[advance..];
            }
            _ => {
                css.feed(b"&");
                rest = &tail[1..];
            }
        }
    }
    css.feed(rest.as_bytes());
}

fn inline_style(tag: &str) -> CssStyle {
    let Some(style) = attr_value(tag, "style") else {
        return CssStyle::default();
    };
    let mut cascade = StyleCascade::default();
    style_declarations(style, |declaration| cascade.apply(&declaration));
    css::cascade_style(&cascade)
}

/// What the book's stylesheets and the element's own `style` attribute say
/// of the element `tag` opens. The attribute goes over the stylesheets.
fn element_style(tag: &str, css: Option<&CssRules<'_>>) -> CssStyle {
    let sheet = css.map(|rules| rules.style_for(tag)).unwrap_or_default();
    sheet.overlay(inline_style(tag))
}

/// [`element_style`] for potentially truncated overflowing start tags.
/// When `from_overflow` is true, any hiding declaration (`display: none` or
/// `visibility: hidden`) is retained only if a truncated `class` or `style`
/// attribute could not have overridden it.
fn element_style_for(tag: &str, css: Option<&CssRules<'_>>, from_overflow: bool) -> CssStyle {
    if !from_overflow {
        return element_style(tag, css);
    }
    let sheet = css.map(|rules| rules.style_for(tag)).unwrap_or_default();
    let inline = inline_style(tag);
    let mut style = sheet.overlay(inline);
    let has_style = has_attribute(tag, "style");
    let has_class = has_attribute(tag, "class");
    if style.display_none() {
        let keep = has_style
            && (has_class
                || (inline.display_none()
                    && (inline.display_important()
                        || !css.is_some_and(|rules| {
                            rules.possible_class_override(tag, CssStyle::has_important_display_show)
                        }))));
        if !keep {
            style.clear_display();
        }
    }
    if style.visibility() == Some(true) {
        let keep = has_style
            && (has_class
                || (inline.visibility() == Some(true)
                    && (inline.visibility_important()
                        || !css.is_some_and(|rules| {
                            rules.possible_class_override(
                                tag,
                                CssStyle::has_important_visibility_show,
                            )
                        }))));
        if !keep {
            style.clear_visibility();
        }
    }
    style
}

fn block_align_for_tag(tag: &str, style: CssStyle) -> Option<TextAlign> {
    style.align().or_else(|| {
        (tag_contains_attr_value(tag, "align", "center")
            || tag_contains_class_word(tag, "center")
            || tag_contains_class_word(tag, "centered")
            || tag_contains_class_word(tag, "title"))
        .then_some(TextAlign::Center)
    })
}

fn table_align_for_tag(tag: &str, style: CssStyle) -> Option<TextAlign> {
    style.align().or_else(|| {
        if tag_contains_style_value(tag, "margin-left", "auto")
            && tag_contains_style_value(tag, "margin-right", "auto")
        {
            Some(TextAlign::Center)
        } else {
            block_align_for_tag(tag, style)
        }
    })
}

fn tag_contains_attr_value(tag: &str, attr: &str, value: &str) -> bool {
    attr_value(tag, attr)
        .map(|found| found.eq_ignore_ascii_case(value))
        .unwrap_or(false)
}

fn tag_contains_class_word(tag: &str, word: &str) -> bool {
    attr_value(tag, "class")
        .map(|classes| {
            classes
                .split_ascii_whitespace()
                .any(|class| class.eq_ignore_ascii_case(word))
        })
        .unwrap_or(false)
}

fn tag_contains_style_value(tag: &str, property: &str, expected: &str) -> bool {
    let Some(style) = attr_value(tag, "style") else {
        return false;
    };
    style.split(';').any(|declaration| {
        let Some((name, value)) = declaration.split_once(':') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case(property)
            && value
                .trim()
                .split_ascii_whitespace()
                .next()
                .map(|value| value.eq_ignore_ascii_case(expected))
                .unwrap_or(false)
    })
}

fn tag_starts_block(tag: &str) -> bool {
    tag_name_is(tag, "p")
        || tag_name_is(tag, "li")
        || tag_name_is(tag, "div")
        || tag_name_is(tag, "section")
        || tag_name_is(tag, "article")
        || tag_name_is(tag, "pre")
        || tag_name_is(tag, "dt")
        || tag_name_is(tag, "dd")
        || tag_name_is(tag, "tr")
}

fn tag_ends_block(tag: &str) -> bool {
    tag_name_is(tag, "p")
        || tag_name_is(tag, "li")
        || tag_name_is(tag, "div")
        || tag_name_is(tag, "section")
        || tag_name_is(tag, "article")
        || tag_name_is(tag, "pre")
        || tag_name_is(tag, "dt")
        || tag_name_is(tag, "dd")
        || tag_name_is(tag, "tr")
}

fn append_owned_text<const N: usize>(out: &mut heapless::String<N>, text: &str) {
    append_owned_text_until_full(out, text);
}

/// Append `text` with its whitespace collapsed, and optionally entities decoded, up to
/// what `out` has room for. Returns the bytes of `text` taken, so a caller
/// can carry the rest into another block.
fn append_owned_text_until_full_inner<const N: usize>(
    out: &mut heapless::String<N>,
    text: &str,
    decode_entities: bool,
) -> usize {
    let mut previous_space = out
        .as_str()
        .chars()
        .last()
        .map(is_html_space)
        .unwrap_or(false);
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let Some((ch, advance)) = next_text_char(rest, decode_entities) else {
            break;
        };
        if is_html_space(ch) {
            if !previous_space && out.push(' ').is_err() {
                break;
            }
            previous_space = true;
        } else {
            if out.push(ch).is_err() {
                break;
            }
            previous_space = false;
        }
        cursor += advance;
    }
    cursor
}

fn append_owned_text_until_full<const N: usize>(
    out: &mut heapless::String<N>,
    text: &str,
) -> usize {
    append_owned_text_until_full_inner(out, text, true)
}

fn append_text_until_full<const N: usize>(out: &mut heapless::String<N>, text: &str) -> usize {
    append_owned_text_until_full_inner(out, text, false)
}

fn append_literal_until_full<const N: usize>(out: &mut heapless::String<N>, text: &str) -> usize {
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        if out.push(ch).is_err() {
            break;
        }
        used = index + ch.len_utf8();
    }
    used
}

fn is_leading_punctuation_char(ch: char) -> bool {
    matches!(
        ch,
        ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\u{2019}' | '\u{201D}'
    )
}

/// Push one block and advance the spine item's stream cursor past it.
///
/// The cursor advances only on a push that succeeded, so a refused block
/// leaves no gap in the coordinate space.
fn push_block_at(
    sink: &mut impl XhtmlBlockSink,
    offset: &mut u32,
    text: &str,
    role: TextRole,
    style: FontStyle,
    align: TextAlign,
    paragraph_end: bool,
) -> Result<(), XhtmlError> {
    push_run_at(
        sink,
        offset,
        text,
        BlockRun::indented(role, style, align),
        paragraph_end,
    )
}

/// What every block of one run shares: its role, style and alignment, and
/// whether its paragraph takes the first-line indent.
#[derive(Clone, Copy)]
struct BlockRun {
    role: TextRole,
    style: FontStyle,
    align: TextAlign,
    mode: TextMode,
}

impl BlockRun {
    const fn indented(role: TextRole, style: FontStyle, align: TextAlign) -> Self {
        Self {
            role,
            style,
            align,
            mode: TextMode::Prose,
        }
    }
}

/// [`push_block_at`] for a run that may be unindented.
fn push_run_at(
    sink: &mut impl XhtmlBlockSink,
    offset: &mut u32,
    text: &str,
    run: BlockRun,
    paragraph_end: bool,
) -> Result<(), XhtmlError> {
    sink.push_text_run(
        text,
        run.role,
        run.style,
        run.align,
        paragraph_end,
        run.mode,
        *offset,
    )?;
    *offset = offset.saturating_add(crate::anchor::block_stream_len(text.len()));
    Ok(())
}

fn flush_sink_block_at_word_boundary<const N: usize>(
    block: &mut heapless::String<N>,
    run: BlockRun,
    sink: &mut impl XhtmlBlockSink,
    offset: &mut u32,
) -> Result<(), XhtmlError> {
    // Only a break with a word before it splits the block. A block whose one
    // space is the one it opens with would emit that space alone, and the
    // layout sink drops a blank fragment and the rest of its paragraph.
    let split = block
        .as_str()
        .trim_end_matches(is_html_space)
        .rfind(is_html_space)
        .filter(|&split| {
            block
                .as_str()
                .get(..split)
                .is_some_and(|word| !word.trim_matches(is_html_space).is_empty())
        });
    let Some(split) = split else {
        // No such break in the block: it goes out whole, and the text after
        // it continues the same paragraph.
        return flush_sink_block_continue(block, run, sink, offset);
    };
    let carry_start = block.as_str()[split..]
        .char_indices()
        .find(|(_, ch)| !is_html_space(*ch))
        .map(|(index, _)| split + index)
        .unwrap_or(block.len());
    let mut carry = heapless::String::<N>::new();
    let _ = carry.push_str(&block.as_str()[carry_start..]);
    let mut emit = heapless::String::<N>::new();
    let _ = emit.push_str(block.as_str()[..split].trim_end_matches(is_html_space));
    let _ = emit.push(' ');
    if !emit.is_empty() {
        push_run_at(sink, offset, emit.as_str(), run, false)?;
    }
    *block = carry;
    Ok(())
}

fn flush_sink_block_continue<const N: usize>(
    block: &mut heapless::String<N>,
    run: BlockRun,
    sink: &mut impl XhtmlBlockSink,
    offset: &mut u32,
) -> Result<(), XhtmlError> {
    if block.as_str().trim_matches(is_html_space).is_empty() {
        block.clear();
        return Ok(());
    }
    let result = push_run_at(sink, offset, block.as_str(), run, false);
    block.clear();
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListKind {
    Ordered,
    Unordered,
}

fn append_list_marker<const N: usize>(
    out: &mut heapless::String<N>,
    counts: &mut [u16; 8],
    kinds: &[ListKind; 8],
    depth: usize,
    emit: bool,
) {
    if depth == 0 {
        if emit {
            append_owned_text(out, "- ");
        }
        return;
    }
    let index = depth - 1;
    counts[index] = counts[index].saturating_add(1);
    if !emit {
        return;
    }
    match kinds[index] {
        ListKind::Unordered => append_owned_text(out, "- "),
        ListKind::Ordered => {
            append_u16(out, counts[index]);
            let _ = out.push('.');
            let _ = out.push(' ');
        }
    }
}

fn append_table_cell_separator<const N: usize>(out: &mut heapless::String<N>) {
    if out
        .as_str()
        .chars()
        .last()
        .map(|ch| !is_html_space(ch))
        .unwrap_or(false)
    {
        let _ = out.push(' ');
    }
}

fn append_u16<const N: usize>(out: &mut heapless::String<N>, value: u16) {
    let mut digits = [0u8; 5];
    let mut len = 0usize;
    let mut remaining = value;
    loop {
        digits[len] = b'0' + (remaining % 10) as u8;
        len += 1;
        remaining /= 10;
        if remaining == 0 {
            break;
        }
    }
    while len > 0 {
        len -= 1;
        let _ = out.push(digits[len] as char);
    }
}

fn flush_sink_block<const N: usize>(
    block: &mut heapless::String<N>,
    run: BlockRun,
    sink: &mut impl XhtmlBlockSink,
    offset: &mut u32,
) -> Result<(), XhtmlError> {
    if block.as_str().trim_matches(is_html_space).is_empty() {
        block.clear();
        return push_run_at(sink, offset, "", run, true);
    }
    let result = push_run_at(sink, offset, block.as_str(), run, true);
    block.clear();
    result
}

/// HTML whitespace (` `, `\t`, `\n`, `\r`, `\x0C`). Unlike `char::is_whitespace`,
/// this leaves `\u{00A0}` (non-breaking space) intact so `Mr.&nbsp;Utterson`
/// stays bound across wraps and leading `&nbsp;` indents are preserved.
fn is_html_space(ch: char) -> bool {
    ch.is_ascii_whitespace()
}

fn is_prose_invisible(ch: char) -> bool {
    ch == '\u{00AD}' || ch == '\u{3000}' || crate::text::is_dropped_layout_char(ch)
}

/// Decode the HTML entity at the start of `input` (`&amp;`, `&#x2014;`, ...).
/// Shared by firmware cache building and host preview so EPUB text renders
/// identically on both sides.
pub fn decode_html_entity(input: &str) -> Option<char> {
    if let Some(decoded) = decode_numeric_entity(input) {
        return Some(decoded);
    }
    let rest = input.strip_prefix('&')?;
    let end = rest.bytes().take(10).position(|b| b == b';')?;
    match &rest[..end] {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{00A0}'),
        "ensp" | "emsp" | "thinsp" => Some(' '),
        "shy" => Some('\u{00AD}'),
        "zwnj" => Some('\u{200C}'),
        "zwj" => Some('\u{200D}'),
        "lrm" => Some('\u{200E}'),
        "rlm" => Some('\u{200F}'),
        "mdash" => Some('—'),
        "ndash" => Some('–'),
        "lsquo" => Some('‘'),
        "rsquo" => Some('’'),
        "sbquo" => Some('‚'),
        "ldquo" => Some('“'),
        "rdquo" => Some('”'),
        "bdquo" => Some('„'),
        "dagger" => Some('†'),
        "Dagger" => Some('‡'),
        "bull" => Some('•'),
        "hellip" => Some('…'),
        "permil" => Some('‰'),
        "prime" => Some('′'),
        "Prime" => Some('″'),
        "lsaquo" => Some('‹'),
        "rsaquo" => Some('›'),
        "oline" => Some('‾'),
        "frasl" => Some('⁄'),
        "euro" => Some('€'),
        "trade" => Some('™'),
        "fnof" => Some('ƒ'),
        "circ" => Some('ˆ'),
        "tilde" => Some('˜'),
        "OElig" => Some('Œ'),
        "oelig" => Some('œ'),
        "Scaron" => Some('Š'),
        "scaron" => Some('š'),
        "Yuml" => Some('Ÿ'),
        // HTML 4 / XHTML 1.0 Latin-1 supplement entities (U+00A1..U+00FF).
        "iexcl" => Some('\u{00A1}'),
        "cent" => Some('\u{00A2}'),
        "pound" => Some('\u{00A3}'),
        "curren" => Some('\u{00A4}'),
        "yen" => Some('\u{00A5}'),
        "brvbar" => Some('\u{00A6}'),
        "sect" => Some('\u{00A7}'),
        "uml" => Some('\u{00A8}'),
        "copy" => Some('\u{00A9}'),
        "ordf" => Some('\u{00AA}'),
        "laquo" => Some('\u{00AB}'),
        "not" => Some('\u{00AC}'),
        "reg" => Some('\u{00AE}'),
        "macr" => Some('\u{00AF}'),
        "deg" => Some('\u{00B0}'),
        "plusmn" => Some('\u{00B1}'),
        "sup2" => Some('\u{00B2}'),
        "sup3" => Some('\u{00B3}'),
        "acute" => Some('\u{00B4}'),
        "micro" => Some('\u{00B5}'),
        "para" => Some('\u{00B6}'),
        "middot" => Some('\u{00B7}'),
        "cedil" => Some('\u{00B8}'),
        "sup1" => Some('\u{00B9}'),
        "ordm" => Some('\u{00BA}'),
        "raquo" => Some('\u{00BB}'),
        "frac14" => Some('\u{00BC}'),
        "frac12" => Some('\u{00BD}'),
        "frac34" => Some('\u{00BE}'),
        "iquest" => Some('\u{00BF}'),
        "Agrave" => Some('\u{00C0}'),
        "Aacute" => Some('\u{00C1}'),
        "Acirc" => Some('\u{00C2}'),
        "Atilde" => Some('\u{00C3}'),
        "Auml" => Some('\u{00C4}'),
        "Aring" => Some('\u{00C5}'),
        "AElig" => Some('\u{00C6}'),
        "Ccedil" => Some('\u{00C7}'),
        "Egrave" => Some('\u{00C8}'),
        "Eacute" => Some('\u{00C9}'),
        "Ecirc" => Some('\u{00CA}'),
        "Euml" => Some('\u{00CB}'),
        "Igrave" => Some('\u{00CC}'),
        "Iacute" => Some('\u{00CD}'),
        "Icirc" => Some('\u{00CE}'),
        "Iuml" => Some('\u{00CF}'),
        "ETH" => Some('\u{00D0}'),
        "Ntilde" => Some('\u{00D1}'),
        "Ograve" => Some('\u{00D2}'),
        "Oacute" => Some('\u{00D3}'),
        "Ocirc" => Some('\u{00D4}'),
        "Otilde" => Some('\u{00D5}'),
        "Ouml" => Some('\u{00D6}'),
        "times" => Some('\u{00D7}'),
        "Oslash" => Some('\u{00D8}'),
        "Ugrave" => Some('\u{00D9}'),
        "Uacute" => Some('\u{00DA}'),
        "Ucirc" => Some('\u{00DB}'),
        "Uuml" => Some('\u{00DC}'),
        "Yacute" => Some('\u{00DD}'),
        "THORN" => Some('\u{00DE}'),
        "szlig" => Some('\u{00DF}'),
        "agrave" => Some('\u{00E0}'),
        "aacute" => Some('\u{00E1}'),
        "acirc" => Some('\u{00E2}'),
        "atilde" => Some('\u{00E3}'),
        "auml" => Some('\u{00E4}'),
        "aring" => Some('\u{00E5}'),
        "aelig" => Some('\u{00E6}'),
        "ccedil" => Some('\u{00E7}'),
        "egrave" => Some('\u{00E8}'),
        "eacute" => Some('\u{00E9}'),
        "ecirc" => Some('\u{00EA}'),
        "euml" => Some('\u{00EB}'),
        "igrave" => Some('\u{00EC}'),
        "iacute" => Some('\u{00ED}'),
        "icirc" => Some('\u{00EE}'),
        "iuml" => Some('\u{00EF}'),
        "eth" => Some('\u{00F0}'),
        "ntilde" => Some('\u{00F1}'),
        "ograve" => Some('\u{00F2}'),
        "oacute" => Some('\u{00F3}'),
        "ocirc" => Some('\u{00F4}'),
        "otilde" => Some('\u{00F5}'),
        "ouml" => Some('\u{00F6}'),
        "divide" => Some('\u{00F7}'),
        "oslash" => Some('\u{00F8}'),
        "ugrave" => Some('\u{00F9}'),
        "uacute" => Some('\u{00FA}'),
        "ucirc" => Some('\u{00FB}'),
        "uuml" => Some('\u{00FC}'),
        "yacute" => Some('\u{00FD}'),
        "thorn" => Some('\u{00FE}'),
        "yuml" => Some('\u{00FF}'),
        // HTML 4 Greek characters.
        "Alpha" => Some('\u{0391}'),
        "Beta" => Some('\u{0392}'),
        "Gamma" => Some('\u{0393}'),
        "Delta" => Some('\u{0394}'),
        "Epsilon" => Some('\u{0395}'),
        "Zeta" => Some('\u{0396}'),
        "Eta" => Some('\u{0397}'),
        "Theta" => Some('\u{0398}'),
        "Iota" => Some('\u{0399}'),
        "Kappa" => Some('\u{039A}'),
        "Lambda" => Some('\u{039B}'),
        "Mu" => Some('\u{039C}'),
        "Nu" => Some('\u{039D}'),
        "Xi" => Some('\u{039E}'),
        "Omicron" => Some('\u{039F}'),
        "Pi" => Some('\u{03A0}'),
        "Rho" => Some('\u{03A1}'),
        "Sigma" => Some('\u{03A3}'),
        "Tau" => Some('\u{03A4}'),
        "Upsilon" => Some('\u{03A5}'),
        "Phi" => Some('\u{03A6}'),
        "Chi" => Some('\u{03A7}'),
        "Psi" => Some('\u{03A8}'),
        "Omega" => Some('\u{03A9}'),
        "alpha" => Some('\u{03B1}'),
        "beta" => Some('\u{03B2}'),
        "gamma" => Some('\u{03B3}'),
        "delta" => Some('\u{03B4}'),
        "epsilon" => Some('\u{03B5}'),
        "zeta" => Some('\u{03B6}'),
        "eta" => Some('\u{03B7}'),
        "theta" => Some('\u{03B8}'),
        "iota" => Some('\u{03B9}'),
        "kappa" => Some('\u{03BA}'),
        "lambda" => Some('\u{03BB}'),
        "mu" => Some('\u{03BC}'),
        "nu" => Some('\u{03BD}'),
        "xi" => Some('\u{03BE}'),
        "omicron" => Some('\u{03BF}'),
        "pi" => Some('\u{03C0}'),
        "rho" => Some('\u{03C1}'),
        "sigmaf" => Some('\u{03C2}'),
        "sigma" => Some('\u{03C3}'),
        "tau" => Some('\u{03C4}'),
        "upsilon" => Some('\u{03C5}'),
        "phi" => Some('\u{03C6}'),
        "chi" => Some('\u{03C7}'),
        "psi" => Some('\u{03C8}'),
        "omega" => Some('\u{03C9}'),
        "thetasym" => Some('\u{03D1}'),
        "upsih" => Some('\u{03D2}'),
        "piv" => Some('\u{03D6}'),
        // HTML 4 Symbols, Arrows, and Math.
        "weierp" => Some('\u{2118}'),
        "image" => Some('\u{2111}'),
        "real" => Some('\u{211C}'),
        "alefsym" => Some('\u{2135}'),
        "larr" => Some('\u{2190}'),
        "uarr" => Some('\u{2191}'),
        "rarr" => Some('\u{2192}'),
        "darr" => Some('\u{2193}'),
        "harr" => Some('\u{2194}'),
        "crarr" => Some('\u{21B5}'),
        "lArr" => Some('\u{21D0}'),
        "uArr" => Some('\u{21D1}'),
        "rArr" => Some('\u{21D2}'),
        "dArr" => Some('\u{21D3}'),
        "hArr" => Some('\u{21D4}'),
        "forall" => Some('\u{2200}'),
        "part" => Some('\u{2202}'),
        "exist" => Some('\u{2203}'),
        "empty" => Some('\u{2205}'),
        "nabla" => Some('\u{2207}'),
        "isin" => Some('\u{2208}'),
        "notin" => Some('\u{2209}'),
        "ni" => Some('\u{220B}'),
        "prod" => Some('\u{220F}'),
        "sum" => Some('\u{2211}'),
        "minus" => Some('\u{2212}'),
        "lowast" => Some('\u{2217}'),
        "radic" => Some('\u{221A}'),
        "prop" => Some('\u{221D}'),
        "infin" => Some('\u{221E}'),
        "ang" => Some('\u{2220}'),
        "and" => Some('\u{2227}'),
        "or" => Some('\u{2228}'),
        "cap" => Some('\u{2229}'),
        "cup" => Some('\u{222A}'),
        "int" => Some('\u{222B}'),
        "there4" => Some('\u{2234}'),
        "sim" => Some('\u{223C}'),
        "cong" => Some('\u{2245}'),
        "asymp" => Some('\u{2248}'),
        "ne" => Some('\u{2260}'),
        "equiv" => Some('\u{2261}'),
        "le" => Some('\u{2264}'),
        "ge" => Some('\u{2265}'),
        "sub" => Some('\u{2282}'),
        "sup" => Some('\u{2283}'),
        "nsub" => Some('\u{2284}'),
        "sube" => Some('\u{2286}'),
        "supe" => Some('\u{2287}'),
        "oplus" => Some('\u{2295}'),
        "otimes" => Some('\u{2297}'),
        "perp" => Some('\u{22A5}'),
        "sdot" => Some('\u{22C5}'),
        "lceil" => Some('\u{2308}'),
        "rceil" => Some('\u{2309}'),
        "lfloor" => Some('\u{230A}'),
        "rfloor" => Some('\u{230B}'),
        "lang" => Some('\u{2329}'),
        "rang" => Some('\u{232A}'),
        "loz" => Some('\u{25CA}'),
        "spades" => Some('\u{2660}'),
        "clubs" => Some('\u{2663}'),
        "hearts" => Some('\u{2665}'),
        "diams" => Some('\u{2666}'),
        _ => None,
    }
}

/// Decode a numeric character reference (`&#8212;` or `&#x2014;`) at the
/// start of `input`.
pub fn decode_numeric_entity(input: &str) -> Option<char> {
    let rest = input.strip_prefix("&#")?;
    let end = rest.find(';')?;
    let entity = &rest[..end];
    let value = if let Some(hex) = entity
        .strip_prefix('x')
        .or_else(|| entity.strip_prefix('X'))
    {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        entity.parse::<u32>().ok()?
    };
    char::from_u32(value)
}

fn push_owned_block<const N: usize, const M: usize>(
    text: heapless::String<N>,
    role: TextRole,
    style: FontStyle,
    align: TextAlign,
    output: &mut Vec<TextBlock<N>, M>,
) -> Result<(), XhtmlError> {
    output
        .push(TextBlock::new(text, role, style, align))
        .map_err(|_| XhtmlError::TooManyRuns)
}

fn trim_owned<const N: usize>(text: &mut heapless::String<N>) {
    while text.as_str().as_bytes().last().copied() == Some(b' ') {
        text.pop();
    }
    let trim_len = text
        .as_str()
        .char_indices()
        .find(|(_, ch)| !is_html_space(*ch))
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    if trim_len == 0 {
        return;
    }
    let mut trimmed = heapless::String::<N>::new();
    let _ = trimmed.push_str(&text.as_str()[trim_len..]);
    *text = trimmed;
}

fn parse_central_entry(bytes: &[u8], cursor: usize) -> Result<(ZipEntry<'_>, usize), ZipError> {
    if read_u32(bytes, cursor)? != 0x0201_4b50 {
        return Err(ZipError::BadCentralDirectory);
    }
    let compression_method = read_u16(bytes, cursor + 10)?;
    let compressed_size = read_u32(bytes, cursor + 20)?;
    let uncompressed_size = read_u32(bytes, cursor + 24)?;
    let name_len = read_u16(bytes, cursor + 28)? as usize;
    let extra_len = read_u16(bytes, cursor + 30)? as usize;
    let comment_len = read_u16(bytes, cursor + 32)? as usize;
    let local_header_offset = read_u32(bytes, cursor + 42)?;
    let name_start = cursor + 46;
    let name_end = name_start
        .checked_add(name_len)
        .ok_or(ZipError::BadCentralDirectory)?;
    let next = name_end
        .checked_add(extra_len)
        .and_then(|value| value.checked_add(comment_len))
        .ok_or(ZipError::BadCentralDirectory)?;
    let name_bytes = bytes
        .get(name_start..name_end)
        .ok_or(ZipError::BadCentralDirectory)?;
    if name_len > MAX_ENTRY_NAME_BYTES {
        return Err(ZipError::NameTooLong);
    }
    let name = core::str::from_utf8(name_bytes).map_err(|_| ZipError::BadCentralDirectory)?;
    Ok((
        ZipEntry {
            name,
            compression_method,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        },
        next,
    ))
}

fn find_eocd(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 22 {
        return None;
    }
    let mut cursor = bytes.len() - 22;
    loop {
        if bytes.get(cursor..cursor + 4) == Some(&[0x50, 0x4b, 0x05, 0x06]) {
            return Some(cursor);
        }
        if cursor == 0 {
            return None;
        }
        cursor -= 1;
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, ZipError> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or(ZipError::BadCentralDirectory)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, ZipError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or(ZipError::BadCentralDirectory)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_exact_at<R>(reader: &mut R, offset: u32, out: &mut [u8]) -> Result<(), ZipError>
where
    R: ReadAt,
{
    let mut filled = 0;
    while filled < out.len() {
        let count = match reader.read_at(offset + filled as u32, &mut out[filled..]) {
            Ok(count) => count,
            Err(_) if reader.read_budget_exceeded() => return Err(ZipError::ReadBudgetExceeded),
            Err(_) => return Err(ZipError::Io),
        };
        if count == 0 {
            return Err(ZipError::Io);
        }
        filled += count;
    }
    Ok(())
}

fn read_exact_stream<R>(reader: &mut R, mut out: &mut [u8]) -> Result<(), ZipError>
where
    R: ByteStream,
{
    while !out.is_empty() {
        let count = reader.read(out).map_err(|_| ZipError::Io)?;
        if count == 0 {
            return Err(ZipError::Io);
        }
        let tmp = out;
        out = &mut tmp[count..];
    }
    Ok(())
}

fn skip_stream<R>(reader: &mut R, mut bytes: usize) -> Result<(), ZipError>
where
    R: ByteStream,
{
    let mut scratch = [0u8; 512];
    while bytes > 0 {
        let count = bytes.min(scratch.len());
        read_exact_stream(reader, &mut scratch[..count])?;
        bytes -= count;
    }
    Ok(())
}

fn next_start_tag<'a>(xml: &'a str, name: &str, from: usize) -> Option<(&'a str, usize)> {
    let mut cursor = XmlCursor::new(xml.get(from..)?);
    while let Some(token) = cursor.next_token() {
        if let Token::Start(tag) = token {
            if tag_name_is(tag, name) {
                return Some((tag, from + cursor.cursor));
            }
        }
    }
    None
}

/// Strip a `#fragment` suffix from an href so it can be compared against
/// spine and manifest paths.
pub fn strip_fragment(value: &str) -> &str {
    value.split('#').next().unwrap_or(value)
}

fn find_attr_value<'a>(xml: &'a str, tag_name: &str, attr: &str) -> Option<&'a str> {
    let mut cursor = 0;
    while let Some((tag, next)) = next_start_tag(xml, tag_name, cursor) {
        if let Some(value) = attr_value(tag, attr) {
            return Some(value);
        }
        cursor = next;
    }
    None
}

/// Read a quoted attribute value by walking whole attributes. A substring
/// inside another value is text, even when it looks like `href='chapter'`.
pub fn attr_value<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    attr_value_inner(tag, name, false)
}

/// Like [`attr_value`], but accepts an unclosed value extending to the end
/// of `tag` when `tag` was truncated (e.g. by tag buffer overflow).
pub fn attr_value_prefix<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    attr_value_inner(tag, name, true)
}

fn attr_value_inner<'a>(tag: &'a str, name: &str, allow_unclosed: bool) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut at = bytes.iter().position(u8::is_ascii_whitespace)?;
    while at < bytes.len() {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let start = at;
        while at < bytes.len() && is_attr_name_byte(bytes[at]) {
            at += 1;
        }
        if start == at {
            return None;
        }
        let matches = &bytes[start..at] == name.as_bytes();
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if bytes.get(at) != Some(&b'=') {
            continue; // A bare attribute has no value; inspect the next one.
        }
        at += 1;
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let quote = *bytes.get(at)?;
        if !matches!(quote, b'\'' | b'"') {
            // XML requires quotes. Skip the entire unsupported value rather
            // than finding a pretend attribute inside it.
            while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            continue;
        }
        at += 1;
        let value_start = at;
        let value_end = match bytes[at..].iter().position(|byte| *byte == quote) {
            Some(pos) => at + pos,
            None if allow_unclosed => bytes.len(),
            None => return None,
        };
        at = (value_end + 1).min(bytes.len());
        if matches {
            // Both boundaries sit beside ASCII quotes in a valid UTF-8 str.
            return Some(&tag[value_start..value_end]);
        }
    }
    None
}

fn is_attr_name_byte(byte: u8) -> bool {
    !byte.is_ascii_whitespace() && !matches!(byte, b'=' | b'/' | b'\'' | b'"')
}

fn style_for(bold_depth: u8, italic_depth: u8) -> FontStyle {
    match (bold_depth > 0, italic_depth > 0) {
        (true, true) => FontStyle::BoldItalic,
        (true, false) => FontStyle::Bold,
        (false, true) => FontStyle::Italic,
        (false, false) => FontStyle::Regular,
    }
}

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests {

    #[test]
    fn zip_distinguishes_a_deterministic_read_limit_from_transient_io() {
        struct RefusingReader {
            budget_exceeded: bool,
        }
        impl super::ReadAt for RefusingReader {
            type Error = ();
            fn len(&mut self) -> Result<u32, ()> {
                Ok(128)
            }
            fn read_at(&mut self, _offset: u32, _out: &mut [u8]) -> Result<usize, ()> {
                Err(())
            }
            fn read_budget_exceeded(&self) -> bool {
                self.budget_exceeded
            }
        }
        for (budget_exceeded, expected) in [
            (true, super::ZipError::ReadBudgetExceeded),
            (false, super::ZipError::Io),
        ] {
            let mut tail = [0u8; 512];
            assert!(matches!(
                super::ZipStream::new(RefusingReader { budget_exceeded }, &mut tail),
                Err(error) if error == expected
            ));
        }
    }

    #[test]
    fn metadata_probe_reads_actual_title_only_and_decodes_chunked_entities() {
        let opf = b"<package><metadata><dc:title>  Caf\xc3\xa9 &amp; Tea  </dc:title></metadata><spine/></package>";
        let title = super::parse_opf_metadata_streamed(|feed| {
            for chunk in opf.chunks(3) {
                feed(chunk)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(title.as_ref().map(|name| name.as_str()), Some("Café & Tea"));
    }

    #[test]
    fn metadata_probe_never_invents_an_untitled_label() {
        for opf in [
            "<package><metadata><dc:creator>Author</dc:creator></metadata></package>",
            "<package><metadata><dc:title>   </dc:title></metadata></package>",
            "<package><metadata><dc:title>incomplete",
        ] {
            assert_eq!(
                super::parse_opf_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap(),
                None
            );
        }
    }

    #[test]
    fn library_metadata_long_title_keeps_terminal_volume_after_256_bytes() {
        let title = std::format!(
            "{} Volume 12.5",
            "A hero with an exceptionally elaborate and surprisingly literal light novel title "
                .repeat(8)
        );
        assert!(title.len() > 256);
        let opf =
            std::format!("<package><metadata><dc:title>{title}</dc:title></metadata></package>");
        let metadata = super::parse_opf_library_metadata_streamed(|feed| {
            for chunk in opf.as_bytes().chunks(3) {
                feed(chunk)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(metadata.volume.as_str(), "12.5");
        assert!(metadata.title.as_ref().unwrap().len() <= 64);
        assert!(metadata.title_suffix.ends_with("Volume 12.5"));
        assert!(metadata.series.is_empty());
    }

    #[test]
    fn library_metadata_records_length_even_when_fragments_repeat() {
        for title in [
            std::format!("{}{}", "A".repeat(64), " Vol. 2"),
            std::format!("{}{}{}", "A".repeat(64), "B".repeat(40), "A".repeat(24)),
            std::format!("{}物語巻末続編", "A".repeat(59)),
        ] {
            let opf = std::format!(
                "<package><metadata><dc:title>{title}</dc:title></metadata></package>"
            );
            let metadata = super::parse_opf_library_metadata_streamed(|feed| {
                for part in opf.as_bytes().chunks(5) {
                    feed(part)?;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(metadata.title_len, title.len().min(255) as u8);
            assert!(!metadata.title_suffix.is_empty());
        }
        let metadata = super::parse_opf_library_metadata_streamed(|feed| {
            feed(b"<package><metadata><dc:title>  Dune  </dc:title></metadata></package>")
        })
        .unwrap();
        assert_eq!(
            metadata.title_len, 4,
            "trimmed whitespace is not part of title"
        );
    }

    /// Pretty-printed OPFs end a title with a newline. On a title that fills
    /// the 64-byte prefix exactly, that newline overflows the prefix and is
    /// then trimmed away, so the prefix is the whole title and no ending is owed.
    #[test]
    fn library_metadata_keeps_no_ending_when_only_trailing_space_overflowed() {
        let title = "A".repeat(64);
        let opf = std::format!(
            "<package><metadata><dc:title>\n  {title}\n</dc:title></metadata></package>"
        );
        let metadata =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert_eq!(metadata.title.as_deref(), Some(title.as_str()));
        assert_eq!(metadata.title_len, 64);
        assert!(
            metadata.title_suffix.is_empty(),
            "a complete title stored a redundant ending: {:?}",
            metadata.title_suffix
        );
    }

    #[test]
    fn library_metadata_epub3_series_refinements_match_their_collection_id() {
        let opf = r##"<package><metadata>
            <dc:title>Standalone title - Vol. 99</dc:title>
            <meta property="belongs-to-collection" id="real">The Series</meta>
            <meta refines="#other" property="group-position">7</meta>
            <meta refines="#real" property="collection-type">series</meta>
            <meta refines="#real" property="group-position">3.5</meta>
            <meta name="calibre:series" content="Fallback Series"/>
            <meta name="calibre:series_index" content="2"/>
        </metadata></package>"##;
        // The first group-position refines another collection and may not
        // override the position belonging to our series.
        let result =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert_eq!(result.series.as_str(), "The Series");
        assert_eq!(result.volume.as_str(), "3.5");
    }

    #[test]
    fn library_metadata_never_mixes_volume_from_a_different_series() {
        let opf = r##"<package><metadata>
            <dc:title>A Certain Series Volume 19</dc:title>
            <meta property="belongs-to-collection" id="a">Series A</meta>
            <meta refines="#a" property="collection-type">series</meta>
            <meta name="calibre:series" content="Series B"/>
            <meta name="calibre:series_index" content="4"/>
        </metadata></package>"##;
        let result =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert_eq!(result.series.as_str(), "Series A");
        assert_eq!(result.volume.as_str(), "19");
    }

    #[test]
    fn library_metadata_resolves_refinements_before_collection() {
        let opf = r##"<package><metadata>
            <dc:title>Standalone title - Vol. 99</dc:title>
            <meta refines="#other" property="collection-type">series</meta>
            <meta refines="#other" property="group-position">8</meta>
            <meta refines="#real" property="group-position">3.5</meta>
            <meta refines="#real" property="collection-type">series</meta>
            <meta property="belongs-to-collection" id="real">The Series</meta>
        </metadata></package>"##;
        let result =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert_eq!(result.series.as_str(), "The Series");
        assert_eq!(result.volume.as_str(), "3.5");
    }

    #[test]
    fn library_metadata_selects_series_after_a_nonseries_collection() {
        let opf = r##"<package><metadata>
            <dc:title>Standalone Vol. 99</dc:title>
            <meta property="belongs-to-collection" id="set">Boxed Set</meta>
            <meta refines="#set" property="collection-type">set</meta>
            <meta refines="#set" property="group-position">7</meta>
            <meta property="belongs-to-collection" id="series">Galaxy Tales</meta>
            <meta refines="#series" property="collection-type">series</meta>
            <meta refines="#series" property="group-position">3</meta>
        </metadata></package>"##;
        let result = super::parse_opf_library_metadata_streamed(|feed| {
            for chunk in opf.as_bytes().chunks(3) {
                feed(chunk)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(result.series.as_str(), "Galaxy Tales");
        assert_eq!(result.volume.as_str(), "3");
    }

    #[test]
    fn library_metadata_refinements_match_their_series_with_multiple_collections() {
        // Both collections are declared before their refinements; the
        // unrelated set may also appear after the series in the OPF.
        let opf = r##"<package><metadata>
            <meta refines="#series" property="group-position">3.5</meta>
            <meta property="belongs-to-collection" id="series">Galaxy Tales</meta>
            <meta property="belongs-to-collection" id="set">Boxed Set</meta>
            <meta refines="#set" property="collection-type">set</meta>
            <meta refines="#set" property="group-position">7</meta>
            <meta refines="#series" property="collection-type">series</meta>
        </metadata></package>"##;
        let result =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert_eq!(result.series.as_str(), "Galaxy Tales");
        assert_eq!(result.volume.as_str(), "3.5");
    }

    #[test]
    fn library_metadata_does_not_match_truncated_series_names() {
        let opf = r##"<package><metadata>
            <dc:title>Standalone Volume 19</dc:title>
            <meta property="belongs-to-collection" id="real">A Very Long Shared Fantasy Series Alpha</meta>
            <meta refines="#real" property="collection-type">series</meta>
            <meta name="calibre:series" content="A Very Long Shared Fantasy Series Beta"/>
            <meta name="calibre:series_index" content="4"/>
        </metadata></package>"##;
        let result =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert_eq!(result.volume.as_str(), "19");
        assert_eq!(result.series.as_str(), "A Very Long Shared Fantasy Serie");

        let matching = r##"<package><metadata>
            <meta property="belongs-to-collection" id="real">Short Series</meta>
            <meta refines="#real" property="collection-type">series</meta>
            <meta name="calibre:series" content="short series"/>
            <meta name="calibre:series_index" content="4"/>
        </metadata></package>"##;
        let result =
            super::parse_opf_library_metadata_streamed(|feed| feed(matching.as_bytes())).unwrap();
        assert_eq!(result.volume.as_str(), "4");
    }

    #[test]
    fn library_metadata_skips_oversized_unrelated_meta_tag() {
        let oversized = std::format!(
            "<package><metadata><dc:title>Valid Title</dc:title><meta name=\"calibre:user_metadata:custom\" content=\"{}\"/></metadata></package>",
            "x".repeat(2048)
        );
        let result = super::parse_opf_library_metadata_streamed(|feed| {
            for chunk in oversized.as_bytes().chunks(7) {
                feed(chunk)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(result.title.unwrap().as_str(), "Valid Title");
    }

    #[test]
    fn library_metadata_calibre_entities_and_fractional_series_index() {
        let opf = r#"<package><metadata>
          <dc:title>Something 2026</dc:title>
          <meta name="calibre:series" content="Cats &amp; Other Tales"/>
          <meta name="calibre:series_index" content="10.5"/>
        </metadata></package>"#;
        let result = super::parse_opf_library_metadata_streamed(|feed| {
            for chunk in opf.as_bytes().chunks(1) {
                feed(chunk)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(result.series.as_str(), "Cats & Other Tales");
        assert_eq!(result.volume.as_str(), "10.5");
    }

    #[test]
    fn library_metadata_calibre_entities_match_epub3_series_without_false_truncation() {
        // The raw attribute exceeds the series budget, but the decoded text
        // fits. Reuse the Calibre index only when the full names agree.
        let opf = r##"<package><metadata>
            <dc:title>Standalone Volume 19</dc:title>
            <meta property="belongs-to-collection" id="real">Cats &amp; Other Tales &amp; More</meta>
            <meta refines="#real" property="collection-type">series</meta>
            <meta name="calibre:series" content="Cats &amp; Other Tales &amp; More"/>
            <meta name="calibre:series_index" content="4.5"/>
        </metadata></package>"##;
        let result = super::parse_opf_library_metadata_streamed(|feed| {
            for chunk in opf.as_bytes().chunks(3) {
                feed(chunk)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(result.series.as_str(), "Cats & Other Tales & More");
        assert_eq!(result.volume.as_str(), "4.5");
    }

    #[test]
    fn library_metadata_rejects_nonseries_collection_and_bare_numbers() {
        let opf = r##"<package><metadata>
            <dc:title>The Year 1984</dc:title>
            <meta property="belongs-to-collection" id="x">The Box Set</meta>
            <meta refines="#x" property="collection-type">set</meta>
            <meta refines="#x" property="group-position">4</meta>
        </metadata></package>"##;
        let result =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert!(result.series.is_empty());
        assert!(result.volume.is_empty());
        for value in [
            "86",
            "The Year 1984",
            "Volume 12X",
            "Book Club 3",
            "Volume 1.2.3",
        ] {
            assert!(super::explicit_volume(value).is_none(), "{value}");
        }
        for (value, expected) in [
            ("My Light Novel (Vol. 13)", "13"),
            ("Long Title: Volume 2", "2"),
            ("Series Book 7", "7"),
            ("Another Series Vol.1.5", "1.5"),
            ("86\u{2014}EIGHTY-SIX, Vol. 7: Mist", "7"),
            ("Sentenced to Be a Hero, Vol. 1: The Prison Records", "1"),
            ("Series Vol. 4 - The Return", "4"),
            (
                "Reign of the Seven Spellblades, Vol. 9 (light novel) (Reign of t",
                "9",
            ),
            ("Stuck in a Time Loop Volume 2 [Complete]", "2"),
            (
                "86\u{2014}EIGHTY SIX: Alter, Vol. 2: Fight, Magical Girl",
                "2",
            ),
        ] {
            assert_eq!(
                super::explicit_volume(value).unwrap().as_str(),
                expected,
                "{value}"
            );
        }
        for value in [
            "My Volume 2-in-1 Edition",
            "Volume 3x: Nope",
            "The Vol.2.5.1 Problem",
        ] {
            assert!(super::explicit_volume(value).is_none(), "{value}");
        }
    }

    /// These titles come from a real library card with no series metadata.
    /// The volume sits before a subtitle or a bracketed note, outside the
    /// 24-byte ending of a long title, so the stored prefix supplies it.
    #[test]
    fn library_metadata_reads_a_volume_before_a_subtitle_or_note() {
        for (title, expected) in [
            (
                "Reign of the Seven Spellblades, Vol. 9 (light novel) \
                 (Reign of the Seven Spellblades (novel))",
                "9",
            ),
            (
                "Sentenced to Be a Hero, Vol. 1: The Prison Records of Penal Hero Unit 9004",
                "1",
            ),
            ("86\u{2014}EIGHTY-SIX, Vol. 7: Mist", "7"),
        ] {
            let opf = std::format!(
                "<package><metadata><dc:title>{title}</dc:title></metadata></package>"
            );
            let metadata =
                super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
            assert_eq!(metadata.volume.as_str(), expected, "{title}");
        }
    }

    /// The stored prefix ends where 64 bytes run out, which can fall inside
    /// a number: "Vol. 12" cut after "Vol. 1". A number reaching the end of
    /// the prefix may have lost digits, so the probe does not take it.
    #[test]
    fn library_metadata_rejects_a_number_cut_by_the_prefix() {
        let head = std::format!("{}, Vol. 1", "A".repeat(56));
        assert_eq!(head.len(), 64);
        let title = std::format!("{head}2: The Subtitle That Runs Well Past The Stored Prefix");
        let opf =
            std::format!("<package><metadata><dc:title>{title}</dc:title></metadata></package>");
        let metadata =
            super::parse_opf_library_metadata_streamed(|feed| feed(opf.as_bytes())).unwrap();
        assert_eq!(metadata.title.as_deref(), Some(head.as_str()));
        assert!(metadata.volume.is_empty(), "took {:?}", metadata.volume);
    }

    #[test]
    fn library_metadata_multibyte_suffix_stays_utf8_and_title_is_bounded() {
        let title = std::format!("{} Vol. 18", "界".repeat(140));
        let opf =
            std::format!("<package><metadata><dc:title>{title}</dc:title></metadata></package>");
        let result = super::parse_opf_library_metadata_streamed(|feed| {
            for chunk in opf.as_bytes().chunks(7) {
                feed(chunk)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(result.title.unwrap().as_str(), "界".repeat(21));
        assert!(result.title_suffix.ends_with("Vol. 18"));
        assert!(result.title_suffix.len() <= crate::catalog::CATALOG_TITLE_SUFFIX_BYTES);
        assert_eq!(result.volume.as_str(), "18");
    }

    #[test]
    fn metadata_probe_truncates_on_utf8_boundary_and_bounds_opf_work() {
        let title = "界".repeat(40);
        let opf =
            std::format!("<package><metadata><dc:title>{title}</dc:title></metadata></package>");
        let found = super::parse_opf_metadata_streamed(|feed| feed(opf.as_bytes()))
            .unwrap()
            .unwrap();
        assert_eq!(found.as_str(), "界".repeat(21));
        let oversized = std::vec![b'x'; 256 * 1024 + 1];
        assert_eq!(
            super::parse_opf_metadata_streamed(|feed| feed(&oversized)),
            Err(super::EpubError::MetadataTooLarge)
        );
    }

    use super::*;
    use std::boxed::Box as StdBox;
    use std::vec::Vec as StdVec;

    struct SliceReader<'a> {
        bytes: &'a [u8],
    }

    impl ReadAt for SliceReader<'_> {
        type Error = ();

        fn len(&mut self) -> Result<u32, Self::Error> {
            Ok(self.bytes.len() as u32)
        }

        fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<usize, Self::Error> {
            let offset = offset as usize;
            let Some(rest) = self.bytes.get(offset..) else {
                return Ok(0);
            };
            let count = out.len().min(rest.len());
            out[..count].copy_from_slice(&rest[..count]);
            Ok(count)
        }
    }

    struct SliceStream<'a> {
        bytes: &'a [u8],
        cursor: usize,
    }

    impl ByteStream for SliceStream<'_> {
        type Error = ();

        fn read(&mut self, out: &mut [u8]) -> Result<usize, Self::Error> {
            let take = out.len().min(self.bytes.len() - self.cursor);
            out[..take].copy_from_slice(&self.bytes[self.cursor..self.cursor + take]);
            self.cursor += take;
            Ok(take)
        }
    }

    #[test]
    fn xml_quoted_greater_than_preserves_tags_and_metadata() {
        let xml = r#"<p title="3 > 2" data-note='a > b'>Words</p>"#;
        let mut cursor = XmlCursor::new(xml);
        assert_eq!(
            cursor.next_token(),
            Some(Token::Start(r#"p title="3 > 2" data-note='a > b'"#))
        );
        assert_eq!(cursor.next_token(), Some(Token::Text("Words")));
        assert_eq!(cursor.next_token(), Some(Token::End("p")));
        assert_eq!(cursor.next_token(), None);
        let container =
            r#"<container><rootfile note="3 > 2" full-path="OPS/book.opf"/></container>"#;
        assert_eq!(
            find_attr_value(container, "rootfile", "full-path"),
            Some("OPS/book.opf")
        );
        // A comment ends at `-->`, so a rootfile inside one is no rootfile.
        let commented = r#"<container><!-- old > <rootfile full-path="old.opf"/> --><rootfile full-path="OPS/book.opf"/></container>"#;
        assert_eq!(
            find_attr_value(commented, "rootfile", "full-path"),
            Some("OPS/book.opf")
        );
        let opf = r#"<package><metadata><dc:title data-note="3 > 2">Real title</dc:title></metadata><manifest><item data-note='a > b' id="chapter" href="chapter.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="chapter"/></spine></package>"#;
        let mut arena = [0u8; 4096];
        let package = parse_opf(
            opf.as_bytes(),
            &mut arena,
            BookId(7),
            "/books/book.epub",
            1234,
            "OPS/book.opf",
        )
        .unwrap();
        assert_eq!(package.meta.title, "Real title");
        assert_eq!(package.spine.len(), 1);
        assert_eq!(
            package.spine.get(0).unwrap().href.of(package.opf_text),
            "chapter.xhtml"
        );
    }

    /// Images as books mark them up, for the hook tests below: alt text
    /// with entities and runs of whitespace, no alt, an empty or blank alt,
    /// an image inside a paragraph, and the two `<svg>` wrappers covers use.
    const IMAGE_MARKUP: &str = concat!(
        r#"<body><p>Before</p>"#,
        r#"<img src="images/a%20b.png#frag" alt="Caf&eacute;  &amp;&#10;  tea"/>"#,
        r#"<img src="b.png"/>"#,
        r#"<img src="c.png" alt=""/>"#,
        r#"<img src="d.png" alt="   "/>"#,
        r#"<p>mid <img alt="x" src="e.png"/> tail</p>"#,
        r#"<div><svg xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 9 9">"#,
        r#"<title>Cover</title><image width="9" height="9" xlink:href="cover.png"/>"#,
        r#"<image href="second.png"/><text>skipped</text></svg></div>"#,
        r#"<p>text <svg><g><image/><image href="i.png"></image></g></svg> more</p>"#,
        r#"<p>After</p></body>"#,
    );

    /// What the parser pushed for [`IMAGE_MARKUP`] before images had hooks,
    /// recorded from that parser: a sink that overrides nothing must keep
    /// receiving exactly this, at the same stream offsets. `true` marks an
    /// image placeholder (italic, centred, the raw `alt`); the rest are
    /// body text, justified. Every push ends its paragraph.
    fn image_markup_placeholders(
    ) -> StdVec<(std::string::String, TextRole, FontStyle, TextAlign, bool)> {
        [
            ("", false),
            ("Before", false),
            ("", false),
            ("Caf&eacute;  &amp;&#10;  tea", true),
            ("", false),
            ("[Image]", true),
            ("", false),
            ("", true),
            ("", false),
            ("   ", true),
            ("", false),
            ("mid ", false),
            ("x", true),
            (" tail", false),
            ("", false),
            ("", false),
            ("", false),
            ("text more", false),
            ("", false),
            ("After", false),
            ("", false),
            ("", false),
        ]
        .into_iter()
        .map(|(text, image)| {
            let (style, align) = if image {
                (FontStyle::Italic, TextAlign::Center)
            } else {
                (FontStyle::Regular, TextAlign::Justify)
            };
            (text.into(), TextRole::Body, style, align, true)
        })
        .collect()
    }

    /// The fragments a sink without image hooks receives, whole and
    /// streamed at several chunk sizes (which must agree), with the stream
    /// offset each push was given.
    fn placeholder_fragments(
        xhtml: &str,
    ) -> StdVec<(
        std::string::String,
        TextRole,
        FontStyle,
        TextAlign,
        bool,
        u32,
    )> {
        #[derive(Default)]
        struct Offsets(
            StdVec<(
                std::string::String,
                TextRole,
                FontStyle,
                TextAlign,
                bool,
                u32,
            )>,
        );
        impl XhtmlBlockSink for Offsets {
            fn push_block(
                &mut self,
                text: &str,
                role: TextRole,
                style: FontStyle,
                align: TextAlign,
                paragraph_end: bool,
                logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                self.0.push((
                    text.into(),
                    role,
                    style,
                    align,
                    paragraph_end,
                    logical_offset,
                ));
                Ok(())
            }
        }
        let mut whole = Offsets::default();
        xhtml_blocks_to_sink(xhtml, None, &mut whole).expect("whole parse");
        for chunk_len in [1usize, 3, 7, 4096] {
            let mut streamed = Offsets::default();
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk feeds");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("finish");
            assert_eq!(whole.0, streamed.0, "chunk size {chunk_len}");
        }
        whole.0
    }

    #[test]
    fn sinks_without_image_hooks_get_the_placeholders_they_always_did() {
        let fragments = placeholder_fragments(IMAGE_MARKUP);
        let pushed: StdVec<_> = fragments
            .iter()
            .map(|(text, role, style, align, end, _)| (text.clone(), *role, *style, *align, *end))
            .collect();
        assert_eq!(pushed, image_markup_placeholders());
        // Each block takes its text and one byte of the stream, images
        // included: the coordinate space saved anchors are stored in.
        let mut offset = 0u32;
        for (text, _, _, _, _, at) in &fragments {
            assert_eq!(*at, offset, "{text:?}");
            offset += crate::anchor::block_stream_len(text.len());
        }
    }

    #[test]
    fn image_hooks_get_raw_sources_in_document_order() {
        #[derive(Default)]
        struct Images(StdVec<std::string::String>);
        impl XhtmlBlockSink for Images {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                paragraph_end: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                if !text.trim().is_empty() {
                    self.0
                        .push(std::format!("text {:?} {paragraph_end}", text.trim()));
                }
                Ok(())
            }
            fn non_inline_image_visible(&self, _src: &str, _alt: Option<&str>) -> bool {
                true
            }
            fn push_image_with_break(
                &mut self,
                src: &str,
                alt: Option<&str>,
                _: bool,
                _offset: u32,
                scene_break_before: bool,
                _context: Option<ImageContext>,
            ) -> Result<(u32, bool), XhtmlError> {
                if scene_break_before {
                    self.0.push("text \"* * *\" true".into());
                }
                self.0.push(std::format!("image {src:?} {alt:?}"));
                Ok((
                    crate::anchor::block_stream_len("* * *".len()) * u32::from(scene_break_before)
                        + 1,
                    true,
                ))
            }
            fn push_svg_image(
                &mut self,
                href: &str,
                _: u32,
                scene_break_before: bool,
            ) -> Result<u32, XhtmlError> {
                if scene_break_before {
                    self.0.push("text \"* * *\" true".into());
                }
                self.0.push(std::format!("svg image {href:?}"));
                Ok(if scene_break_before { 7 } else { 1 })
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
        }
        let run = |xhtml: &str| {
            let mut whole = Images::default();
            xhtml_blocks_to_sink(xhtml, None, &mut whole).expect("whole parse");
            for chunk_len in [1usize, 3, 7, 4096] {
                let mut streamed = Images::default();
                let mut tokenizer = StreamingXmlTokenizer::new();
                let mut parser = XhtmlBlockStreamParser::new(false);
                for chunk in xhtml.as_bytes().chunks(chunk_len) {
                    tokenizer
                        .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                        .expect("chunk feeds");
                }
                tokenizer
                    .finish_xhtml_blocks(&mut parser, &mut streamed)
                    .expect("finish");
                assert_eq!(whole.0, streamed.0, "chunk size {chunk_len}");
            }
            whole.0
        };
        assert_eq!(
            run(IMAGE_MARKUP),
            [
                r#"text "Before" true"#,
                r#"image "images/a%20b.png#frag" Some("Caf&eacute;  &amp;&#10;  tea")"#,
                r#"image "b.png" None"#,
                r#"image "c.png" Some("")"#,
                r#"image "d.png" Some("   ")"#,
                // The open paragraph ends before the image, as it always has.
                r#"text "mid" true"#,
                r#"image "e.png" Some("x")"#,
                r#"text "tail" true"#,
                // Only the first svg image with a reference; its title, the
                // second image and the svg's text stay skipped.
                r#"svg image "cover.png""#,
                r#"text "text" true"#,
                r#"svg image "i.png""#,
                r#"text "more" true"#,
                r#"text "After" true"#,
            ]
        );
        // An svg outside the body, or nested in a skipped element, reports
        // nothing; a sink that does not ask for svg images hears nothing of
        // them (see the placeholder test above).
        assert_eq!(
            run(concat!(
                r#"<html><head><svg><image href="head.png"/></svg></head>"#,
                r#"<body><div style="display:none"><svg><image href="hidden.png"/></svg></div>"#,
                r#"<p>Only text</p></body></html>"#,
            )),
            [r#"text "Only text" true"#]
        );
    }

    /// Everything a sink that keeps images in their paragraphs hears, in
    /// order, with the stream offset of each call, for a whole parse and
    /// for streamed ones at several chunk sizes (which must agree). Images
    /// take one byte of the stream, as a sink showing them answers.
    fn inline_image_events(xhtml: &str) -> StdVec<std::string::String> {
        #[derive(Default)]
        struct Inline(StdVec<std::string::String>);
        impl XhtmlBlockSink for Inline {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                style: FontStyle,
                _: TextAlign,
                paragraph_end: bool,
                offset: u32,
            ) -> Result<(), XhtmlError> {
                self.0.push(std::format!(
                    "text {text:?} {style:?} {paragraph_end} @{offset}"
                ));
                Ok(())
            }
            fn push_image_with_break(
                &mut self,
                src: &str,
                alt: Option<&str>,
                floated: bool,
                offset: u32,
                scene_break_before: bool,
                _context: Option<ImageContext>,
            ) -> Result<(u32, bool), XhtmlError> {
                let mut img_offset = offset;
                let mut break_taken = 0u32;
                if scene_break_before {
                    self.0
                        .push(std::format!("text \"* * *\" Regular true @{offset}"));
                    break_taken = crate::anchor::block_stream_len("* * *".len());
                    img_offset += break_taken;
                }
                let kind = if floated { "floated image" } else { "image" };
                self.0
                    .push(std::format!("{kind} {src:?} {alt:?} @{img_offset}"));
                Ok((break_taken + 1, true))
            }
            fn push_svg_image(
                &mut self,
                href: &str,
                offset: u32,
                scene_break_before: bool,
            ) -> Result<u32, XhtmlError> {
                let mut img_offset = offset;
                if scene_break_before {
                    self.0
                        .push(std::format!("text \"* * *\" Regular true @{offset}"));
                    img_offset += 6;
                }
                self.0
                    .push(std::format!("svg image {href:?} @{img_offset}"));
                Ok(if scene_break_before { 7 } else { 1 })
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
            fn wants_inline_images(&self) -> bool {
                true
            }
        }
        let mut whole = Inline::default();
        xhtml_blocks_to_sink(xhtml, None, &mut whole).expect("whole parse");
        for chunk_len in [1usize, 3, 7, 4096] {
            let mut streamed = Inline::default();
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk feeds");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("finish");
            assert_eq!(whole.0, streamed.0, "chunk size {chunk_len}");
        }
        // The empty pushes that end a paragraph, unless one ends nothing
        // but another: drop runs of them to keep the expectations legible.
        let mut events: StdVec<std::string::String> = StdVec::new();
        for event in whole.0 {
            if event.starts_with(r#"text "" Regular true"#)
                && events.last().is_some_and(|last| last.contains(" true @"))
            {
                continue;
            }
            events.push(event);
        }
        events
    }

    #[test]
    fn inline_image_sinks_keep_images_in_their_paragraph() {
        // Mid-sentence: the run before ends without ending the paragraph,
        // with its space, and the text after keeps its own. The image takes
        // one byte of the stream between them.
        assert_eq!(
            inline_image_events(
                r#"<body><p>Complete the <img alt="PICT" src="t12x.png"/> AEBG.</p></body>"#
            ),
            [
                r#"text "" Regular true @0"#,
                r#"text "Complete the " Regular false @1"#,
                r#"image "t12x.png" Some("PICT") @15"#,
                r#"text " AEBG." Regular true @16"#,
            ]
        );
        // At the paragraph's start, and at its end.
        assert_eq!(
            inline_image_events(
                r#"<body><p><img src="a.png"/>Start</p><p>End <img src="e.png"/></p></body>"#
            ),
            [
                r#"text "" Regular true @0"#,
                r#"image "a.png" None @1"#,
                r#"text "Start" Regular true @2"#,
                r#"text "End " Regular false @9"#,
                r#"image "e.png" None @14"#,
                r#"text "" Regular true @15"#,
            ]
        );
        // A paragraph of images alone, and a lone space between styled
        // runs and an image, which stays before the image.
        assert_eq!(
            inline_image_events(
                r#"<body><p><img src="x.png"/> <img src="y.png"/></p><p><i>a</i> <img src="z.png"/>b</p></body>"#
            ),
            [
                r#"text "" Regular true @0"#,
                r#"image "x.png" None @1"#,
                r#"text " " Regular false @2"#,
                r#"image "y.png" None @4"#,
                r#"text "" Regular true @5"#,
                r#"text "a" Italic false @7"#,
                r#"text " " Regular false @9"#,
                r#"image "z.png" None @11"#,
                r#"text "b" Regular true @12"#,
            ]
        );
        // svg images still end their paragraph.
        assert_eq!(
            inline_image_events(
                r#"<body><p>text <svg><image href="i.png"/></svg> more</p></body>"#
            ),
            [
                r#"text "" Regular true @0"#,
                r#"text "text " Regular true @1"#,
                r#"svg image "i.png" @7"#,
                r#"text " more" Regular true @8"#,
            ]
        );
    }

    #[test]
    fn a_figure_s_caption_is_a_paragraph_of_its_own() {
        let figure = concat!(
            r#"<body><figure><img alt="A plate" src="plate.png"/>"#,
            r#"<figcaption>The plate, a caption.</figcaption></figure></body>"#,
        );
        assert_eq!(
            inline_image_events(figure),
            [
                r#"text "" Regular true @0"#,
                r#"image "plate.png" Some("A plate") @1"#,
                r#"text "" Regular true @2"#,
                r#"text "The plate, a caption." Regular true @3"#,
            ]
        );
        // A sink that keeps images out of its lines hears what it always
        // did: the figure is no block to it.
        let pushed: StdVec<_> = placeholder_fragments(figure)
            .into_iter()
            .filter(|fragment| !fragment.0.is_empty())
            .map(|fragment| fragment.0)
            .collect();
        assert_eq!(pushed, ["A plate", "The plate, a caption."]);
    }

    #[test]
    fn images_in_left_floated_blocks_say_so() {
        // Rackham's Alice: a drop cap floated in a block of its own, then
        // the paragraph it starts.
        assert_eq!(
            inline_image_events(concat!(
                r#"<body><div class="chapter">CHAPTER III</div>"#,
                r#"<div class="figleft" style="width: 75px;">"#,
                "\n",
                r#"<img alt="T" src="t.png" title="" id="img_images_t.png"/>"#,
                "\n",
                r#"</div><div class="unindent">HEY were indeed</div></body>"#,
            )),
            [
                r#"text "" Regular true @0"#,
                r#"text "CHAPTER III" Regular true @1"#,
                // The line break before the image is a space, and a space
                // at a block's start is the sink's to drop.
                r#"text " " Regular false @14"#,
                r#"floated image "t.png" Some("T") @16"#,
                r#"text "" Regular true @17"#,
                r#"text "HEY were indeed" Regular true @19"#,
            ]
        );
        // A float in the style says so too; the float ends with its block.
        assert_eq!(
            inline_image_events(concat!(
                r#"<body><p style="float: left"><img alt="A" src="a.png"/></p>"#,
                r#"<p class="figcenter"><img alt="A" src="a.png"/></p></body>"#,
            )),
            [
                r#"text "" Regular true @0"#,
                r#"floated image "a.png" Some("A") @1"#,
                r#"text "" Regular true @2"#,
                r#"image "a.png" Some("A") @4"#,
                r#"text "" Regular true @5"#,
            ]
        );
    }

    #[test]
    fn held_alt_text_is_the_placeholder_text() {
        let long = "é and &amp; ".repeat(30);
        for (alt, expected) in [
            (None, "[Image]"),
            (Some(""), ""),
            (Some("   "), " "),
            (Some("Caf&eacute;  &amp;&#10;  tea"), "Café & tea"),
            (Some(" lead and trail "), " lead and trail "),
            (Some("&bogus; &#x2014;"), "&bogus; \u{2014}"),
        ] {
            let mut out = [0u8; 160];
            let len = image_alt_text(alt, &mut out);
            assert_eq!(
                core::str::from_utf8(&out[..len]).unwrap(),
                expected,
                "{alt:?}"
            );
        }
        let mut out = [0u8; 160];
        let len = image_alt_text(Some(long.as_str()), &mut out);
        assert!(core::str::from_utf8(&out[..len]).is_ok());
        assert!(len > 150);
        // A short buffer cuts on a character boundary.
        let mut out = [0u8; 5];
        let len = image_alt_text(Some("abcé"), &mut out);
        assert_eq!(&out[..len], "abcé".as_bytes());
        let mut out = [0u8; 4];
        let len = image_alt_text(Some("abcé"), &mut out);
        assert_eq!(&out[..len], b"abc");
    }

    #[test]
    fn drop_cap_alts_are_a_letter() {
        for alt in ["T", "&quot;C", "\"Y", "'A", " T ", "\u{201C}H", "\u{C9}"] {
            assert!(alt_is_initial(alt), "{alt:?}");
        }
        for alt in [
            "", " ", "TH", "1", "\"1", "Alice", "A cat", "[Image]", "--", "T.",
        ] {
            assert!(!alt_is_initial(alt), "{alt:?}");
        }
    }

    #[test]
    fn xml_quoted_greater_than_matches_streamed_xhtml() {
        let xhtml = r#"<body><p title="3 > 2">Words</p><p title='a > b'>More words</p></body>"#;
        let mut whole = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(xhtml, None, &mut whole).unwrap();
        assert_eq!(whole.fragments.len(), 2);
        assert_eq!(whole.fragments[0].0, "Words");
        assert_eq!(whole.fragments[1].0, "More words");
        for chunk_len in [1, 7, 4096] {
            let mut streamed = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .unwrap();
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .unwrap();
            assert_eq!(streamed.fragments, whole.fragments);
        }
        assert_eq!(
            XmlCursor::new(r#"<p title="unterminated > text"#).next_token(),
            None
        );
        // An apostrophe in an opaque declaration/comment is not an attribute.
        assert_eq!(
            XmlCursor::new("<!-- don't stop --><p>text</p>").next_token(),
            Some(Token::Start("p"))
        );
    }

    #[test]
    fn parses_nested_opf_path_and_spine() {
        let opf = r#"
            <package>
              <metadata>
                <dc:title>Flowers for Algernon</dc:title>
                <dc:creator>Daniel Keyes</dc:creator>
              </metadata>
              <manifest>
                <item id="chap1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
                <item id="cover" href="images/cover.jpg" media-type="image/jpeg"/>
              </manifest>
              <spine><itemref idref="chap1"/></spine>
            </package>
        "#;

        let mut arena = [0u8; 4096];
        let package = parse_opf(
            opf.as_bytes(),
            &mut arena,
            BookId(7),
            "/books/flowers.epub",
            1234,
            "OPS/package.opf",
        )
        .expect("opf parses");

        assert_eq!(package.meta.title, "Flowers for Algernon");
        assert_eq!(package.meta.author, "Daniel Keyes");
        assert_eq!(package.meta.cover_status, CoverStatus::Present);
        assert_eq!(package.cover_href, Some("images/cover.jpg"));
        assert_eq!(package.spine.len(), 1);
        assert_eq!(
            package.spine.get(0).unwrap().href.of(package.opf_text),
            "text/ch1.xhtml"
        );
    }

    #[derive(Default)]
    struct RecordingSink {
        fragments: StdVec<(std::string::String, TextRole, FontStyle, TextAlign, bool)>,
    }

    impl XhtmlBlockSink for RecordingSink {
        fn push_block(
            &mut self,
            text: &str,
            role: TextRole,
            style: FontStyle,
            align: TextAlign,
            paragraph_end: bool,
            _logical_offset: u32,
        ) -> Result<(), XhtmlError> {
            if !text.is_empty() {
                self.fragments
                    .push((text.into(), role, style, align, paragraph_end));
            }
            Ok(())
        }
    }

    /// One paragraph as the parser pushed it: its text, and the style,
    /// alignment and indent of its last block that held text.
    #[derive(Debug, PartialEq)]
    struct Paragraph {
        text: std::string::String,
        style: FontStyle,
        align: TextAlign,
        unindented: bool,
    }

    fn paragraph(text: &str, style: FontStyle, align: TextAlign, unindented: bool) -> Paragraph {
        Paragraph {
            text: text.into(),
            style,
            align,
            unindented,
        }
    }

    #[derive(Default)]
    struct ParagraphSink {
        open: Option<Paragraph>,
        done: StdVec<Paragraph>,
    }

    impl ParagraphSink {
        fn push(
            &mut self,
            text: &str,
            style: FontStyle,
            align: TextAlign,
            paragraph_end: bool,
            unindented: bool,
        ) {
            if !text.is_empty() {
                let open = self
                    .open
                    .get_or_insert_with(|| paragraph("", style, align, unindented));
                open.text.push_str(text);
                (open.style, open.align, open.unindented) = (style, align, unindented);
            }
            if paragraph_end {
                self.done.extend(self.open.take());
            }
        }
    }

    impl XhtmlBlockSink for ParagraphSink {
        fn push_block(
            &mut self,
            text: &str,
            _role: TextRole,
            style: FontStyle,
            align: TextAlign,
            paragraph_end: bool,
            _logical_offset: u32,
        ) -> Result<(), XhtmlError> {
            self.push(text, style, align, paragraph_end, false);
            Ok(())
        }

        fn push_text_run(
            &mut self,
            text: &str,
            _role: TextRole,
            style: FontStyle,
            align: TextAlign,
            paragraph_end: bool,
            mode: TextMode,
            _logical_offset: u32,
        ) -> Result<(), XhtmlError> {
            self.push(text, style, align, paragraph_end, mode != TextMode::Prose);
            Ok(())
        }
    }

    /// The paragraphs of `xhtml`, which the streamed front end must push
    /// the same when it is fed a few bytes at a time.
    fn paragraphs(xhtml: &str) -> StdVec<Paragraph> {
        let mut whole = ParagraphSink::default();
        xhtml_blocks_to_sink(xhtml, None, &mut whole).expect("parses");
        let mut streamed = ParagraphSink::default();
        let mut tokenizer = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(true);
        for chunk in xhtml.as_bytes().chunks(5) {
            tokenizer
                .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                .expect("streams");
        }
        tokenizer
            .finish_xhtml_blocks(&mut parser, &mut streamed)
            .expect("finishes");
        assert_eq!(whole.done, streamed.done, "streamed");
        whole.done
    }

    /// A book's stylesheets by ZIP path, and the rule table a build keeps
    /// from one of its chapters to the next.
    struct StyledBook {
        sheets: StdVec<(std::string::String, std::string::String)>,
        table: StdVec<u8>,
        state: CssTableState,
        /// Times a chapter stopped for its stylesheets.
        loads: usize,
    }

    impl StyledBook {
        fn new(sheets: &[(&str, &str)]) -> Self {
            Self {
                sheets: sheets
                    .iter()
                    .map(|(path, css)| ((*path).into(), (*css).into()))
                    .collect(),
                table: std::vec![0; 2048],
                state: CssTableState::default(),
                loads: 0,
            }
        }

        fn load(&mut self, chapter_path: &str, rules: &mut CssRules<'_>) {
            self.loads += 1;
            rules.begin_load();
            for index in 0..MAX_STYLESHEET_LINKS {
                let Some(href) = rules.linked_href(index) else {
                    break;
                };
                let mut resolved = [0; MAX_ENTRY_NAME_BYTES];
                let href = if chapter_path.is_empty() {
                    href
                } else {
                    let Ok(path) =
                        crate::image::path::resolve_image_path(chapter_path, href, &mut resolved)
                    else {
                        continue;
                    };
                    path
                };
                let sheet = self.sheets.iter().find(|(path, _)| *path == href);
                if let Some((_, css)) = sheet {
                    rules.begin_linked_sheet(index);
                    // Cut where a card read might cut it.
                    for chunk in css.as_bytes().chunks(7) {
                        rules.feed(chunk);
                    }
                    rules.end_sheet();
                }
            }
            rules.finish_load();
        }

        /// The book's next chapter as a build parses it into a sink:
        /// streamed, and started over once when it wants stylesheets. The
        /// second sink is the whole-document front end's, from the table
        /// as the build left it.
        fn parse<S: XhtmlBlockSink + Default>(&mut self, xhtml: &str) -> (S, S) {
            self.parse_at("", xhtml)
        }

        fn parse_at<S: XhtmlBlockSink + Default>(
            &mut self,
            chapter_path: &str,
            xhtml: &str,
        ) -> (S, S) {
            let mut table = core::mem::take(&mut self.table);
            let mut rules = CssRules::resume(&mut table, self.state);
            let mut loaded = false;
            let streamed = loop {
                let mut sink = S::default();
                let mut tokenizer = StreamingXmlTokenizer::new();
                let mut parser = XhtmlBlockStreamParser::new(false);
                rules.begin_chapter_at(!loaded, chapter_path);
                let fed = xhtml.as_bytes().chunks(5).try_for_each(|chunk| {
                    tokenizer.feed_xhtml_blocks(chunk, &mut parser, Some(&mut rules), &mut sink)
                });
                match fed {
                    Ok(()) => {
                        tokenizer
                            .finish_xhtml_blocks(&mut parser, &mut sink)
                            .expect("finishes");
                        break sink;
                    }
                    Err(XhtmlError::StylesheetsWanted) => {
                        assert!(rules.wants_stylesheets());
                        assert!(!loaded, "asked twice");
                        loaded = true;
                        self.load(chapter_path, &mut rules);
                    }
                    Err(err) => panic!("{err:?}"),
                }
            };
            let mut whole = S::default();
            xhtml_blocks_to_sink_at(xhtml, chapter_path, Some(&mut rules), &mut whole)
                .expect("parses");
            self.state = rules.state();
            self.table = table;
            (streamed, whole)
        }

        /// The paragraphs of the book's next chapter.
        fn chapter(&mut self, xhtml: &str) -> StdVec<Paragraph> {
            let (streamed, whole) = self.parse::<ParagraphSink>(xhtml);
            assert_eq!(whole.done, streamed.done, "whole document");
            streamed.done
        }
    }

    /// The text of a chapter body under one stylesheet, block by block as
    /// the parser pushed it, with each block's style and alignment. Blocks
    /// of one style that follow each other in a paragraph are joined, since
    /// the streamed front end cuts its text where its input was cut.
    fn styled_runs(css: &str, body: &str) -> StdVec<(std::string::String, FontStyle, TextAlign)> {
        let mut book = StyledBook::new(&[("book.css", css)]);
        let chapter = chapter_with_head("<link rel=\"stylesheet\" href=\"book.css\"/>", body);
        let (streamed, whole) = book.parse::<RecordingSink>(&chapter);
        let joined = |sink: RecordingSink| {
            let mut runs: StdVec<(std::string::String, FontStyle, TextAlign)> = StdVec::new();
            let mut open = false;
            for (text, _, style, align, paragraph_end) in sink.fragments {
                match runs.last_mut() {
                    Some(last) if open && (last.1, last.2) == (style, align) => {
                        last.0.push_str(&text)
                    }
                    _ => runs.push((text, style, align)),
                }
                open = !paragraph_end;
            }
            runs
        };
        let streamed = joined(streamed);
        assert_eq!(joined(whole), streamed, "whole document");
        streamed
    }

    fn run(
        text: &str,
        style: FontStyle,
        align: TextAlign,
    ) -> (std::string::String, FontStyle, TextAlign) {
        (text.into(), style, align)
    }

    fn chapter_with_head(head: &str, body: &str) -> std::string::String {
        std::format!("<html><head><title>T</title>{head}</head><body>{body}</body></html>")
    }

    fn aligns(paragraphs: &[Paragraph]) -> StdVec<(&str, TextAlign)> {
        paragraphs
            .iter()
            .map(|paragraph| (paragraph.text.as_str(), paragraph.align))
            .collect()
    }

    #[test]
    fn a_linked_stylesheet_aligns_the_elements_it_names() {
        let mut book = StyledBook::new(&[(
            "../css/book.css",
            "p { text-align: left } .mid { text-align: center }\n\
             p.full { text-align: justify } h2.full { text-align: center }\n\
             div p { text-align: center }",
        )]);
        let chapter = chapter_with_head(
            "<link href=\"../css/book.css\" rel=\"stylesheet\" type=\"text/css\"/>",
            "<p>one</p><p class=\"mid\">two</p><p class=\"x full\">three</p>\
             <div class=\"mid\">four</div><div><p>five</p></div>\
             <p class=\"mid\" style=\"text-align: justify\">six</p>\
             <p class=\"mid\" style=\"color: red\">seven</p>",
        );
        assert_eq!(
            aligns(&book.chapter(&chapter)),
            [
                ("one", TextAlign::Left),
                ("two", TextAlign::Center),
                ("three", TextAlign::Justify),
                ("four", TextAlign::Center),
                // A selector with a combinator is not cut down to `p`.
                ("five", TextAlign::Left),
                ("six", TextAlign::Justify),
                ("seven", TextAlign::Center),
            ]
        );
        assert_eq!(book.loads, 1);
    }

    #[test]
    fn stylesheets_load_once_for_chapters_that_link_the_same_ones() {
        let mut book = StyledBook::new(&[
            ("a.css", ".mid { text-align: center }"),
            ("b.css", ".mid { text-align: left }"),
        ]);
        let linking = |hrefs: &[&str]| {
            let head: std::string::String = hrefs
                .iter()
                .map(|href| std::format!("<link rel=\"stylesheet\" href=\"{href}\"/>"))
                .collect();
            chapter_with_head(&head, "<p class=\"mid\">text</p>")
        };
        let align = |book: &mut StyledBook, hrefs: &[&str]| book.chapter(&linking(hrefs))[0].align;
        assert_eq!(align(&mut book, &["a.css"]), TextAlign::Center);
        assert_eq!(align(&mut book, &["a.css"]), TextAlign::Center);
        assert_eq!(align(&mut book, &["a.css"]), TextAlign::Center);
        assert_eq!(book.loads, 1);
        // No links: the table is kept and not used.
        assert_eq!(align(&mut book, &[]), TextAlign::Justify);
        assert_eq!(align(&mut book, &["a.css"]), TextAlign::Center);
        assert_eq!(book.loads, 1);
        // Other links, and the later stylesheet goes over the earlier.
        assert_eq!(align(&mut book, &["a.css", "b.css"]), TextAlign::Left);
        assert_eq!(align(&mut book, &["b.css", "a.css"]), TextAlign::Center);
        assert_eq!(book.loads, 3);
        // A stylesheet the book does not hold is asked for once.
        assert_eq!(align(&mut book, &["gone.css"]), TextAlign::Justify);
        assert_eq!(align(&mut book, &["gone.css"]), TextAlign::Justify);
        assert_eq!(book.loads, 4);
    }

    #[test]
    fn relative_stylesheets_are_cached_by_chapter_directory() {
        let mut book = StyledBook::new(&[
            ("part1/style.css", ".mid { text-align: center }"),
            ("part2/style.css", ".mid { text-align: right }"),
        ]);
        let chapter = chapter_with_head(
            r#"<link rel="stylesheet" href="style.css"/>"#,
            r#"<p class="mid">text</p>"#,
        );
        for (path, alignment, loads) in [
            ("part1/a.xhtml", TextAlign::Center, 1),
            ("part1/b.xhtml", TextAlign::Center, 1),
            ("part2/a.xhtml", TextAlign::Right, 2),
            ("part2/b.xhtml", TextAlign::Right, 2),
            ("part1/c.xhtml", TextAlign::Center, 3),
        ] {
            let (streamed, whole) = book.parse_at::<ParagraphSink>(path, &chapter);
            assert_eq!(aligns(&streamed.done), [("text", alignment)], "{path}");
            assert_eq!(whole.done, streamed.done);
            assert_eq!(book.loads, loads, "{path}");
        }
    }

    #[test]
    fn a_style_element_styles_its_own_chapter() {
        let mut book = StyledBook::new(&[("a.css", ".mid { text-align: left }")]);
        let styled = chapter_with_head(
            "<link rel=\"stylesheet\" href=\"a.css\"/>\
             <style type=\"text/css\">/* <![CDATA[ */ .mid { text-align: center } \
             p.own { text-align: left } /* ]]> */</style>\
             <style type=\"text/x-other\">.own { text-align: center }</style>\
             <style>div &gt; p { text-align: center } p &amp; { } &#x2e;ent { text-align: center }</style>\
             <style>.late{text-align:center}</style>",
            "<p class=\"mid\">one</p><p class=\"own\">two</p><p class=\"late\">three</p>\
             <div><p>four</p></div><p class=\"ent\">five</p>",
        );
        let expected = [
            ("one", TextAlign::Center),
            ("two", TextAlign::Left),
            ("three", TextAlign::Center),
            // `div &gt; p` is `div > p`, which the table leaves out.
            ("four", TextAlign::Justify),
            ("five", TextAlign::Center),
        ];
        assert_eq!(aligns(&book.chapter(&styled)), expected);
        // The next chapter has the linked rules and none of those.
        let plain = chapter_with_head(
            "<link rel=\"stylesheet\" href=\"a.css\"/>",
            "<p class=\"mid\">one</p><p class=\"own\">two</p><p class=\"late\">three</p>",
        );
        assert_eq!(
            aligns(&book.chapter(&plain)),
            [
                ("one", TextAlign::Left),
                ("two", TextAlign::Justify),
                ("three", TextAlign::Justify),
            ]
        );
        assert_eq!(aligns(&book.chapter(&styled)), expected);
        assert_eq!(book.loads, 1);
    }

    #[test]
    fn only_a_stylesheet_link_in_the_head_is_followed() {
        let mut book = StyledBook::new(&[("a.css", ".mid { text-align: center }")]);
        for head in [
            "<link rel=\"alternate stylesheet\" href=\"a.css\"/>",
            "<link rel=\"icon\" href=\"a.css\"/>",
            "<link href=\"a.css\"/>",
            "<link rel=\"stylesheet\"/>",
            "<link rel=\"stylesheet\" href=\"\"/>",
        ] {
            let chapter = chapter_with_head(head, "<p class=\"mid\">text</p>");
            assert_eq!(
                book.chapter(&chapter)[0].align,
                TextAlign::Justify,
                "{head}"
            );
        }
        let in_body = chapter_with_head(
            "",
            "<link rel=\"stylesheet\" href=\"a.css\"/>\
             <style>.mid { text-align: center }</style><p class=\"mid\">text</p>",
        );
        assert_eq!(
            aligns(&book.chapter(&in_body)),
            [("text", TextAlign::Justify)]
        );
        assert_eq!(book.loads, 0);
        let open_form = chapter_with_head(
            "<link rel=\"StyleSheet\" href=\"a.css\"></link>",
            "<p class=\"mid\">text</p>",
        );
        assert_eq!(book.chapter(&open_form)[0].align, TextAlign::Center);
    }

    #[test]
    fn damaged_stylesheets_leave_the_chapter_its_text() {
        for css in [
            "",
            "}}}}",
            "{{{{",
            ".mid { text-align: center",
            ".mid { text-align: center } /* open",
            ".mid { text-align: \"center }",
            "@media screen { .mid { text-align: center }",
            "\u{feff}\0\\",
            ".mid { text-align: center } \\",
        ] {
            let mut book = StyledBook::new(&[("a.css", css)]);
            let chapter = chapter_with_head(
                "<link rel=\"stylesheet\" href=\"a.css\"/>",
                "<p class=\"mid\">text</p><p>more</p>",
            );
            let found = book.chapter(&chapter);
            assert_eq!(found.len(), 2, "{css:?}");
            assert_eq!(found[1].align, TextAlign::Justify, "{css:?}");
        }
        // A `<style>` that never closes takes the rest of the head with it
        // and the body still reads.
        let mut book = StyledBook::new(&[]);
        let found = book.chapter(
            "<html><head><style>.mid { text-align: center </head>\
             <body><p class=\"mid\">text</p></body></html>",
        );
        assert_eq!(aligns(&found), [("text", TextAlign::Justify)]);
    }

    #[test]
    fn italic_and_bold_come_from_classes_and_the_style_attribute() {
        let css = ".i { font-style: italic } .b { font-weight: bold }\n\
                   .n { font-style: normal; font-weight: 400 }\n\
                   p.all { font-style: oblique; font-weight: 700 }";
        let found = styled_runs(
            css,
            "<p>a <span class=\"i\">b <span class=\"b\">c</span> d</span> e \
             <em>f <span class=\"n\">g</span> h</em> i</p>\
             <p class=\"all\">j <b class=\"n\">k</b> l</p><p>m</p>\
             <p>n <span style=\"font-weight: bold\">o</span> \
             <span class=\"i\" style=\"font-style: normal\">p</span></p>",
        );
        let body = |text, style| run(text, style, TextAlign::Justify);
        assert_eq!(
            found,
            [
                body("a ", FontStyle::Regular),
                body("b ", FontStyle::Italic),
                body("c", FontStyle::BoldItalic),
                body(" d", FontStyle::Italic),
                body(" e ", FontStyle::Regular),
                body("f ", FontStyle::Italic),
                body("g", FontStyle::Regular),
                body(" h", FontStyle::Italic),
                body(" i", FontStyle::Regular),
                body("j ", FontStyle::BoldItalic),
                // `b` is bold by its tag and the class takes that back.
                body("k", FontStyle::Regular),
                body(" l", FontStyle::BoldItalic),
                body("m", FontStyle::Regular),
                body("n ", FontStyle::Regular),
                body("o", FontStyle::Bold),
                body(" p", FontStyle::Regular),
            ]
        );
    }

    #[test]
    fn a_heading_keeps_its_weight_and_takes_a_style() {
        let found = styled_runs(
            "h2 { font-weight: normal; font-style: italic; text-align: left }\n\
             blockquote { font-style: normal }",
            "<h2>Title <span style=\"font-weight: normal\">light</span></h2>\
             <blockquote>Quoted</blockquote><p>Prose</p>",
        );
        assert_eq!(
            found,
            [
                run("Title ", FontStyle::BoldItalic, TextAlign::Center),
                run("light", FontStyle::Italic, TextAlign::Center),
                // A blockquote is italic until the book says otherwise.
                run("Quoted", FontStyle::Regular, TextAlign::Left),
                run("Prose", FontStyle::Regular, TextAlign::Justify),
            ]
        );
    }

    #[test]
    fn body_and_tables_inherit_styles_after_stylesheet_restart() {
        let mut book = StyledBook::new(&[("a.css", "body { font-style: italic }")]);
        let chapter = r#"<html><head><link rel="stylesheet" href="a.css"/></head>
            <body style="text-align:right; text-indent:0"><p>Text</p><table><tr><td>A</td></tr>
            <tr style="text-align:left"><td>B</td></tr></table>
            <table style="text-align:center"><tr><td>C</td></tr></table></body></html>"#;
        let found = book.chapter(chapter);
        assert_eq!(book.loads, 1);
        assert_eq!(
            aligns(&found),
            [
                ("Text", TextAlign::Right),
                ("A", TextAlign::Right),
                ("B", TextAlign::Left),
                ("C", TextAlign::Center),
            ]
        );
        assert!(found
            .iter()
            .all(|p| p.style == FontStyle::Italic && p.unindented));
        let found =
            paragraphs(r#"<body style="font-style:italic; text-align:right"><p>Text</p></body>"#);
        assert_eq!(
            found,
            [paragraph(
                "Text",
                FontStyle::Italic,
                TextAlign::Right,
                false
            )]
        );
    }

    #[test]
    fn pre_preserves_spaces_across_empty_style_runs() {
        let found = paragraphs("<body><pre>a<em> </em>b<strong>  </strong>c</pre></body>");
        assert_eq!(texts(&found), ["a b \u{a0}c"]);
    }

    #[test]
    fn pre_blank_line_keeps_retained_spaces_and_single_fallback_nbsp() {
        let found = styled_paragraphs(
            "",
            "<pre>A\n    \nB</pre><pre>A\n<em>   </em>\nB</pre><pre>A\n\nB</pre>",
        );
        assert_eq!(
            texts(&found),
            [
                "A",
                "\u{a0}\u{a0}\u{a0}\u{a0}",
                "B",
                "A",
                "\u{a0}\u{a0}\u{a0}",
                "B",
                "A",
                "\u{a0}",
                "B",
            ]
        );
    }

    #[test]
    fn oversized_tag_honors_complete_inline_hide_without_applying_sheet_rules() {
        let long_title = "a".repeat(1100);
        let xhtml = std::format!(
            "<html><head><style>p {{ font-weight: bold }}</style></head>\
             <body>\
             <p style=\"display:none\" title=\"{long_title}\">HiddenPara</p>\
             <svg><g style=\"display:none\" title=\"{long_title}\"><image href=\"h.png\"/></g><image href=\"v.png\"/></svg>\
             <p>After</p>\
             </body></html>"
        );
        let whole = paragraphs(&xhtml);
        assert_eq!(texts(&whole), ["After"]);

        let body_hidden = std::format!(
            "<html><body style=\"display:none\" title=\"{long_title}\"><p>BodyHidden</p></body></html>"
        );
        assert!(paragraphs(&body_hidden).is_empty());

        #[derive(Default)]
        struct SvgSink {
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for SvgSink {
            fn push_block(
                &mut self,
                _: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                _: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                Ok(())
            }
            fn push_svg_image(&mut self, href: &str, _: u32, _: bool) -> Result<u32, XhtmlError> {
                self.events.push(std::format!("svg {href:?}"));
                Ok(1)
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
        }
        let mut whole_svg = SvgSink::default();
        xhtml_blocks_to_sink(&xhtml, None, &mut whole_svg).expect("whole parses");
        let mut streamed_svg = SvgSink::default();
        let mut tok = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        for chunk in xhtml.as_bytes().chunks(7) {
            tok.feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed_svg)
                .expect("stream parses");
        }
        tok.finish_xhtml_blocks(&mut parser, &mut streamed_svg)
            .expect("finishes");
        assert_eq!(whole_svg.events, ["svg \"v.png\""]);
        assert_eq!(streamed_svg.events, whole_svg.events);
    }

    #[test]
    fn unitless_exponent_does_not_replace_valid_length_or_weight() {
        let found = styled_paragraphs(
            ".indent { text-indent: 0; text-indent: 1e0 } \
             .zero { text-indent: 2em; text-indent: 0e0 } \
             .tiny { text-indent: 2em; text-indent: 1e-10em } \
             .margin { margin-top: 2em; margin-top: 1e0 } \
             .exp-px { margin-top: 2e1px } \
             .exp-em { margin-top: 2e-1em } \
             .weight { font-weight: bold; font-weight: 7e2 }",
            "<p class=\"indent\">I</p>\
             <p class=\"zero\">Z</p>\
             <p class=\"tiny\">T</p>\
             <p class=\"margin\">M</p>\
             <p class=\"exp-px\">PX</p>\
             <p class=\"exp-em\">EM</p>\
             <p class=\"weight\">W</p>",
        );
        assert_eq!(
            texts(&found),
            ["I", "Z", "T", "* * *", "M", "PX", "EM", "W"]
        );
        assert!(found[0].unindented);
        assert!(found[1].unindented);
        assert!(!found[2].unindented);
        assert_eq!(found[7].style, FontStyle::Bold);

        let exp_scene = styled_paragraphs(
            ".exp-scene { margin-top: 2e1px }",
            "<p>A</p><p class=\"exp-scene\">B</p>",
        );
        assert_eq!(texts(&exp_scene), ["A", "* * *", "B"]);

        for decl in [
            "margin-top: 20000000e-7em",
            "margin-top: 20000000000000000000000e-22em",
            "margin-top: 0.0000002e7em",
        ] {
            let css = std::format!(".big {{ {decl} }}");
            let found = styled_paragraphs(&css, "<p>A</p><p class=\"big\">B</p>");
            assert_eq!(texts(&found), ["A", "* * *", "B"], "{decl}");
        }
    }

    #[test]
    fn typographic_space_entities_are_not_css_whitespace() {
        let xhtml = concat!(
            "<html><head><style>",
            ".snbsp { display:none&nbsp; } .semsp { display:none&emsp; } ",
            ".ctl { font-style: italic }",
            "</style></head><body>",
            "<p class=\"ctl\">Control</p>",
            "<p style=\"display:none&emsp;\">InlineNamed</p>",
            "<p style=\"display:none&#8195;\">InlineNum</p>",
            "<p class=\"snbsp\">StyleNbsp</p>",
            "<p class=\"semsp\">StyleEmsp</p>",
            "</body></html>",
        );
        let mut buf = [0u8; 1024];
        let mut rules = CssRules::new(&mut buf);
        rules.begin_chapter(true);
        let mut sink = ParagraphSink::default();
        xhtml_blocks_to_sink(xhtml, Some(&mut rules), &mut sink).expect("parses");
        assert_eq!(
            texts(&sink.done),
            [
                "Control",
                "InlineNamed",
                "InlineNum",
                "StyleNbsp",
                "StyleEmsp",
            ]
        );
        assert_eq!(sink.done[0].style, FontStyle::Italic);

        let sheet_found = styled_paragraphs(
            "p.sheet { display:none&emsp; } p.num { display:none&#8195; }",
            "<p class=\"sheet\">SheetNamed</p><p class=\"num\">SheetNum</p>",
        );
        assert_eq!(texts(&sheet_found), ["SheetNamed", "SheetNum"]);
    }

    #[test]
    fn vec_sink_does_not_emit_orphan_break_for_empty_image_placeholder() {
        let mut buf = [0u8; 1024];
        let mut rules = CssRules::new(&mut buf);
        rules.begin_chapter(true);
        let mut blocks = heapless::Vec::<TextBlock<64>, 8>::new();
        xhtml_text_blocks_with_css(
            "<html><head><style>.top { margin-top: 2em }</style></head>\
             <body><p>Before</p><p class=\"top\"><img src=\"gone.png\" alt=\"\"/></p></body></html>",
            Some(&mut rules),
            &mut blocks,
        )
        .expect("blocks fit");
        let extracted: StdVec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(extracted, ["Before"]);
    }

    #[test]
    fn text_align_reaches_the_blocks_inside_the_element_that_sets_it() {
        let found = styled_runs(
            ".r { text-align: right } .c { text-align: center } .e { text-align: end }",
            "<div class=\"r\"><p>a</p><p class=\"c\">b</p>c<h3>d</h3>e</div><p>f</p>\
             <p class=\"e\">g<br/>h</p><p>i</p>\
             <blockquote class=\"r\"><p>j</p></blockquote><p>k</p>\
             <p><span class=\"r\">l</span></p>\
             <div style=\"text-align: right\"><div class=\"c\"><p>m</p></div><p>n</p></div><p>o</p>",
        );
        let aligned: StdVec<(&str, TextAlign)> = found
            .iter()
            .map(|(text, _, align)| (text.as_str(), *align))
            .collect();
        assert_eq!(
            aligned,
            [
                ("a", TextAlign::Right),
                ("b", TextAlign::Center),
                ("c", TextAlign::Right),
                ("d", TextAlign::Center),
                ("e", TextAlign::Right),
                ("f", TextAlign::Justify),
                ("g", TextAlign::Right),
                ("h", TextAlign::Right),
                ("i", TextAlign::Justify),
                ("j", TextAlign::Right),
                ("k", TextAlign::Justify),
                // `text-align` on an inline element moves nothing.
                ("l", TextAlign::Justify),
                ("m", TextAlign::Center),
                ("n", TextAlign::Right),
                ("o", TextAlign::Justify),
            ]
        );
    }

    #[test]
    fn a_class_can_hide_an_element_and_the_style_attribute_can_show_it() {
        let found = styled_runs(
            ".h { display: none } .v { visibility: hidden }",
            "<p>a<span class=\"h\">b<span>c</span></span>d</p>\
             <div class=\"h\"><p>e</p><div class=\"h\">f</div>g</div><p class=\"v\">h</p>\
             <p class=\"h\" style=\"display: block\">i</p>\
             <p hidden=\"hidden\" style=\"display: block\">j</p>\
             <p class=\"x h y\">k</p><p class=\"h\"/><p>l</p>",
        );
        let text: StdVec<&str> = found.iter().map(|(text, _, _)| text.as_str()).collect();
        assert_eq!(text, ["ad", "i", "l"]);
    }

    #[test]
    fn styled_elements_past_the_frame_limit_and_empty_ones_leave_the_style_alone() {
        let css = ".i { font-style: italic } .b { font-weight: bold } .r { text-align: right }";
        // Alternating so that each element changes something.
        let mut body = std::string::String::from("<p>");
        for depth in 0..ELEMENT_FRAMES + 1 {
            let class = if depth % 2 == 0 { "i" } else { "b" };
            body.push_str(&std::format!("<span class=\"{class}\">"));
        }
        body.push_str("deep");
        for _ in 0..ELEMENT_FRAMES + 1 {
            body.push_str("</span>");
        }
        body.push_str(" out<span class=\"i\"/> still</p><p class=\"r\"/><p>next</p>");
        let found = styled_runs(css, &body);
        assert_eq!(
            found,
            [
                run("deep", FontStyle::BoldItalic, TextAlign::Justify),
                run(" out still", FontStyle::Regular, TextAlign::Justify),
                run("next", FontStyle::Regular, TextAlign::Justify),
            ]
        );
        // With every frame taken by alternating italic/normal changes, a bold
        // element inside changes nothing, and its end tag puts back nothing
        // it did not take.
        let alt_css =
            ".i { font-style: italic } .n { font-style: normal } .b { font-weight: bold }";
        let mut body = std::string::String::from("<p>");
        for k in 0..ELEMENT_FRAMES {
            let class = if k % 2 == 0 { "i" } else { "n" };
            body.push_str(&std::format!(
                "<span class=\"{class}\">x</span><span class=\"{class}\">"
            ));
        }
        body.push_str("<span class=\"b\">deep</span>");
        for _ in 0..ELEMENT_FRAMES {
            body.push_str("</span>");
        }
        body.push_str("out</p>");
        let found = styled_runs(alt_css, &body);
        assert!(found
            .last()
            .is_some_and(|(text, style, align)| text.ends_with("out")
                && *style == FontStyle::Regular
                && *align == TextAlign::Justify));
        assert!(found
            .iter()
            .all(|(_, style, _)| !matches!(style, FontStyle::Bold | FontStyle::BoldItalic)));
    }

    #[test]
    fn unbalanced_tags_do_not_leave_a_style_on_for_the_rest_of_the_chapter() {
        let css = ".i { font-style: italic } .r { text-align: right }";
        let found = styled_runs(
            css,
            "<div class=\"r\"><p><span class=\"i\">a</p></div><p>b</p></span></x></y><p>c</p>\
             <p class=\"i\">d<br>e</br></p><p>f</p>",
        );
        assert_eq!(
            found,
            [
                run("a", FontStyle::Italic, TextAlign::Right),
                // The missing end tag keeps the `div` open one element
                // longer. The stray end tags after `b` close it.
                run("b", FontStyle::Regular, TextAlign::Right),
                run("c", FontStyle::Regular, TextAlign::Justify),
                run("d", FontStyle::Italic, TextAlign::Justify),
                run("e", FontStyle::Italic, TextAlign::Justify),
                run("f", FontStyle::Regular, TextAlign::Justify),
            ]
        );
    }

    /// The paragraphs of a chapter body under one stylesheet.
    fn styled_paragraphs(css: &str, body: &str) -> StdVec<Paragraph> {
        let mut book = StyledBook::new(&[("book.css", css)]);
        book.chapter(&chapter_with_head(
            "<link rel=\"stylesheet\" href=\"book.css\"/>",
            body,
        ))
    }

    fn texts(paragraphs: &[Paragraph]) -> StdVec<&str> {
        paragraphs
            .iter()
            .map(|paragraph| paragraph.text.as_str())
            .collect()
    }

    #[test]
    fn text_indent_of_nothing_takes_the_indent_from_a_paragraph() {
        let css = "p { margin: 0 } .first { text-indent: 0 } .in { text-indent: 1.5em }\n\
                   .block { text-indent: 0; margin: 1em 0 } .poem { text-indent: 0em }";
        let found = styled_paragraphs(
            css,
            "<p>a</p><p class=\"first\">b</p><p>c</p><p class=\"block\">d</p>\
             <div class=\"poem\"><p>e</p><p class=\"in\">f</p><p>g</p></div><p>h</p>\
             <p style=\"text-indent: 0\">i</p><p><span class=\"first\">j</span></p>\
             <p class=\"first\"/><p>k</p><blockquote class=\"first\">l</blockquote>",
        );
        let unindented: StdVec<(&str, bool)> = found
            .iter()
            .map(|paragraph| (paragraph.text.as_str(), paragraph.unindented))
            .collect();
        assert_eq!(
            unindented,
            [
                ("a", false),
                ("b", true),
                ("c", false),
                // Set apart by its margins in the book, by the indent here.
                ("d", false),
                ("e", true),
                ("f", false),
                ("g", true),
                ("h", false),
                ("i", true),
                ("j", false),
                ("k", false),
                ("l", true),
            ]
        );
        // A rule for every paragraph is the book's way to set them apart.
        let found = styled_paragraphs("p { text-indent: 0 }", "<p>a</p><p>b</p>");
        assert!(found.iter().all(|paragraph| !paragraph.unindented));
    }

    #[test]
    fn white_space_keeps_the_lines_and_spacing_of_a_block() {
        let css = ".pre { white-space: pre } .wrap { white-space: pre-wrap }\n\
                   .line { white-space: pre-line } .norm { white-space: normal }";
        let found = styled_paragraphs(
            css,
            "<p class=\"pre\">a  b\n  c\n</p><p>d  e</p>\
             <div class=\"line\">\n  one   two\n\n  three\n</div>\
             <pre class=\"norm\">x\n  y</pre>\
             <div class=\"wrap\"><p>k</p>\n<p class=\"norm\">l  m</p>n\n</div>\
             <p><span class=\"pre\">o  p</span></p>\
             <div class=\"line\"><pre>q  r</pre></div>",
        );
        let line = |text: &str, align| paragraph(text, FontStyle::Regular, align, true);
        let prose = |text: &str| paragraph(text, FontStyle::Regular, TextAlign::Justify, false);
        assert_eq!(
            found,
            [
                line("a \u{a0}b", TextAlign::Left),
                line("\u{a0}\u{a0}c", TextAlign::Left),
                prose("d e"),
                line("\u{a0}", TextAlign::Justify),
                line("one two", TextAlign::Justify),
                line("\u{a0}", TextAlign::Justify),
                line("three", TextAlign::Justify),
                prose("x y"),
                line("k", TextAlign::Left),
                line("\u{a0}", TextAlign::Left),
                prose("l m"),
                line("n", TextAlign::Left),
                prose("o p"),
                line("q \u{a0}r", TextAlign::Left),
            ]
        );
    }

    #[test]
    fn a_large_margin_between_paragraphs_is_a_scene_break() {
        let css = "p { margin: 0 } .first { margin-top: 2em } .last { margin-bottom: 30px }\n\
                   .all { margin: 2em 0 } .gap { margin: 3em 0 }\n\
                   .mid { text-align: center; margin: 2em 0 }";
        let found = styled_paragraphs(
            css,
            "<p class=\"first\">a</p><p>b</p><p class=\"first\">c</p>\
             <p class=\"last\">d</p><p>e</p><p>f</p><div class=\"gap\"/><p>g</p>\
             <h2>T</h2><p class=\"first\">h</p><p class=\"all\">i</p><p>j</p>\
             <p class=\"mid\">* * *</p><p>k</p><hr/><p class=\"first\">l</p><p>ll</p>\
             <div class=\"first\"><p>m</p><p>n</p></div>\
             <p style=\"margin-bottom: 2em\">o</p><img src=\"x.png\" alt=\"\"/><p>p</p>\
             <p class=\"last\">q</p>",
        );
        assert_eq!(
            texts(&found),
            [
                // The chapter's first paragraph follows nothing.
                "a", "b", "* * *", "c", "d", "* * *", "e", "f", "* * *", "g", "T", "h",
                // One set apart on both sides breaks no scene.
                "i", "j", "* * *", "k", "* * *", "l", "ll", "* * *", "m", "n", "o", "* * *", "p",
                "q",
            ]
        );
        let stars: StdVec<&Paragraph> = found
            .iter()
            .filter(|paragraph| paragraph.text == "* * *")
            .collect();
        assert!(stars
            .iter()
            .all(|star| star.align == TextAlign::Center && star.style == FontStyle::Regular));
    }

    #[test]
    fn comments_in_stylesheets_cannot_hide_visible_paragraphs() {
        let found = styled_paragraphs(
            "p { dis/**/play: none } .visible { visibility: hid/**/den }",
            r#"<p>Visible</p><p class="visible">Still visible</p>"#,
        );
        assert_eq!(texts(&found), ["Visible", "Still visible"]);
        let chapter = chapter_with_head("<style>p { dis/**/play: none }</style>", "<p>Visible</p>");
        let mut book = StyledBook::new(&[]);
        assert_eq!(texts(&book.chapter(&chapter)), ["Visible"]);
    }

    #[test]
    fn explicitly_closed_empty_insets_mark_scene_breaks() {
        for spacer in [
            r#"<p style="margin:2em"/>"#,
            r#"<p style="margin:2em"></p>"#,
            r#"<p style="margin:2em"> <span> </span> </p>"#,
            r#"<div class="gap"><p></p></div>"#,
        ] {
            let body = std::format!("<p>Before</p>{spacer}<p>After</p>");
            let found = styled_paragraphs(".gap { margin: 2em }", &body);
            assert_eq!(texts(&found), ["Before", "* * *", "After"], "{spacer}");
        }
        let found = styled_paragraphs(
            ".gap { margin: 2em }",
            "<p>Before</p><div class=\"gap\"><p><em>Inset</em></p></div><p>After</p>",
        );
        assert_eq!(texts(&found), ["Before", "Inset", "After"]);
    }

    #[test]
    fn a_margin_every_paragraph_has_is_not_a_scene_break() {
        let css = ".top { margin-top: 2em } .bottom { margin-bottom: 2em }";
        for body in [
            "<p>a</p><p class=\"top\">b</p><p class=\"top\">c</p><p class=\"top\">d</p>",
            "<p class=\"bottom\">b</p><p class=\"bottom\">c</p><p class=\"bottom\">d</p>",
            "<div><p class=\"bottom\">b</p></div><div><p class=\"bottom\">c</p></div>\
             <div><p class=\"bottom\">d</p></div>",
            "<p>a</p><p class=\"top\"/><p>b</p><p class=\"top\"/><p>c</p><p class=\"top\"/><p>d</p>",
        ] {
            let found = styled_paragraphs(css, body);
            let breaks = found
                .iter()
                .filter(|paragraph| paragraph.text == "* * *")
                .count();
            assert!(breaks <= 1, "{body}: {:?}", texts(&found));
        }
        // A rule for every paragraph is the book's spacing.
        let found = styled_paragraphs("p { margin: 2em 0 0 }", "<p>a</p><p>b</p><div>c</div>");
        assert_eq!(texts(&found), ["a", "b", "c"]);
    }

    #[test]
    fn cite_is_italic() {
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(
            "<p>As <cite>Middlemarch</cite> has it.</p>",
            None,
            &mut sink,
        )
        .expect("parses");
        let styles: StdVec<_> = sink
            .fragments
            .iter()
            .map(|fragment| (fragment.0.as_str(), fragment.2))
            .collect();
        assert_eq!(
            styles,
            [
                ("As ", FontStyle::Regular),
                ("Middlemarch", FontStyle::Italic),
                (" has it.", FontStyle::Regular),
            ]
        );
    }

    #[test]
    fn digits_in_sup_take_their_superscript_forms() {
        let found = paragraphs(
            "<p>word<sup>14</sup> and<sup><a href=\"#n2\">[2]</a></sup> then 90<sup>a</sup>\
             <sup/>7 x<sup>0356789</sup></p>",
        );
        assert_eq!(
            found,
            [paragraph(
                "word\u{b9}\u{2074} and[\u{b2}] then 90a7 x\u{2070}\u{b3}\u{2075}\u{2076}\u{2077}\u{2078}\u{2079}",
                FontStyle::Regular,
                TextAlign::Justify,
                false,
            )]
        );
    }

    #[test]
    fn pre_keeps_its_lines_and_spacing() {
        let found = paragraphs(
            "<p>Before.</p>\n<pre>\nfn main() {\r\n    let x  = 1;\n\n\tx\n}\n  </pre><p>After.</p>",
        );
        let pre = |text| paragraph(text, FontStyle::Regular, TextAlign::Left, true);
        let prose = |text| paragraph(text, FontStyle::Regular, TextAlign::Justify, false);
        assert_eq!(
            found,
            [
                prose("Before."),
                pre("fn main() {"),
                pre("\u{a0}\u{a0}\u{a0}\u{a0}let x \u{a0}= 1;"),
                pre("\u{a0}"),
                pre("\u{a0}\u{a0}\u{a0}\u{a0}x"),
                pre("}"),
                prose("After."),
            ]
        );
    }

    #[test]
    fn pre_with_inline_markup_keeps_one_line_per_source_line() {
        let found = paragraphs("<pre><code>a &lt; b\n  <b>c</b> d</code></pre><p>x<pre/>y</p>");
        assert_eq!(
            found,
            [
                paragraph("a < b", FontStyle::Italic, TextAlign::Left, true),
                paragraph("\u{a0}\u{a0}c d", FontStyle::Italic, TextAlign::Left, true),
                // An empty `<pre/>` ends the paragraph and leaves prose as
                // it was.
                paragraph("x", FontStyle::Regular, TextAlign::Justify, false),
                paragraph("y", FontStyle::Regular, TextAlign::Justify, false),
            ]
        );
    }

    /// A text node with one short word and then a run without a space to
    /// within a few bytes of the block: the block fills, the word-boundary
    /// flush splits after that word and hands nearly the whole run back as
    /// carry, and the character that did not fit still does not. Every byte
    /// of the node is still delivered.
    #[test]
    fn a_run_that_overfills_the_block_twice_keeps_the_rest_of_the_node() {
        let mut run = std::string::String::from("<p>a ");
        for _ in 0..127 {
            run.push('世');
        }
        run.push('1');
        run.push_str("界界界 and the rest of the paragraph.</p>");
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(&run, None, &mut sink).expect("parses");
        let joined: std::string::String = sink
            .fragments
            .iter()
            .map(|fragment| fragment.0.as_str())
            .collect();
        let expected = run
            .strip_prefix("<p>")
            .and_then(|body| body.strip_suffix("</p>"))
            .expect("fixture has paragraph tags");
        assert_eq!(joined, expected, "lost text");
        let (last, body) = sink.fragments.split_last().expect("blocks");
        assert!(last.4, "the paragraph ends with its last block");
        assert!(
            body.iter().all(|fragment| !fragment.4),
            "no block before the last ends the paragraph: {:?}",
            sink.fragments
        );
    }

    /// The same run opening a pretty-printed paragraph, after the newline
    /// and indent that follow its tag. The block's only space is the one it
    /// opens with, so it goes out whole: that space alone would be a blank
    /// fragment, and the layout sink drops a blank fragment and the rest of
    /// its paragraph.
    #[test]
    fn a_run_after_leading_whitespace_leaves_no_blank_fragment() {
        let mut run = std::string::String::from("<p>\n  ");
        for _ in 0..127 {
            run.push('世');
        }
        run.push('1');
        run.push_str("界界界 and the rest of the paragraph.</p>");
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(&run, None, &mut sink).expect("parses");
        assert!(
            sink.fragments
                .iter()
                .all(|fragment| !fragment.0.trim().is_empty()),
            "a blank fragment: {:?}",
            sink.fragments
        );
        let joined: std::string::String = sink
            .fragments
            .iter()
            .map(|fragment| fragment.0.as_str())
            .collect();
        let expected = run
            .strip_prefix("<p>")
            .and_then(|body| body.strip_suffix("</p>"))
            .expect("fixture has paragraph tags")
            .trim_start();
        assert_eq!(joined.trim_start(), expected, "lost text");
        let (last, body) = sink.fragments.split_last().expect("blocks");
        assert!(last.4, "the paragraph ends with its last block");
        assert!(
            body.iter().all(|fragment| !fragment.4),
            "no block before the last ends the paragraph: {:?}",
            sink.fragments
        );
    }

    /// A run with no whitespace at all, longer than one block: it crosses
    /// blocks as one paragraph, the way a run with spaces does.
    #[test]
    fn an_unbroken_run_longer_than_a_block_stays_one_paragraph() {
        let mut run = std::string::String::from("<p>");
        for index in 0..900 {
            run.push(char::from(b'a' + (index % 26) as u8));
        }
        run.push_str("</p>");
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(&run, None, &mut sink).expect("parses");
        assert!(sink.fragments.len() > 1, "{:?}", sink.fragments.len());
        let joined: std::string::String = sink
            .fragments
            .iter()
            .map(|fragment| fragment.0.as_str())
            .collect();
        let expected = run
            .strip_prefix("<p>")
            .and_then(|body| body.strip_suffix("</p>"))
            .expect("fixture has paragraph tags");
        assert_eq!(joined, expected, "every byte delivered, in order");
        let (last, body) = sink.fragments.split_last().expect("blocks");
        assert!(last.4);
        assert!(
            body.iter().all(|fragment| !fragment.4),
            "{:?}",
            sink.fragments
        );
    }

    #[test]
    fn xml_attributes_ignore_names_inside_quoted_values() {
        let tag = r#"a title="an href='wrong.xhtml' example" data-href="also-wrong.xhtml" href = 'chapter.xhtml'"#;
        assert_eq!(attr_value(tag, "href"), Some("chapter.xhtml"));
        assert_eq!(attr_value(r#"a title="href='wrong.xhtml'""#, "href"), None);
        assert_eq!(
            attr_value(
                r#"p title='an align="center" example' align="right""#,
                "align"
            ),
            Some("right")
        );
        assert_eq!(
            attr_value(r#"p title="class='note'" disabled class="body""#, "class"),
            Some("body")
        );
        assert_eq!(
            attr_value(r#"p title="unterminated href='wrong.xhtml'"#, "href"),
            None
        );
    }

    #[test]
    fn xml_tags_end_outside_quoted_values() {
        let xml =
            r#"<rootfile title="1 > 0, full-path='wrong.opf'" full-path="OEBPS/content.opf"/>"#;
        assert_eq!(
            find_attr_value(xml, "rootfile", "full-path"),
            Some("OEBPS/content.opf")
        );
        let mut cursor = XmlCursor::new(
            r#"<!-- it's --><?foo it's okay?><a title='1 > 0' href="c.xhtml">C</a>"#,
        );
        assert_eq!(
            cursor.next_token(),
            Some(Token::Start(r#"a title='1 > 0' href="c.xhtml""#))
        );
        assert_eq!(cursor.next_token(), Some(Token::Text("C")));
    }

    #[test]
    fn xhtml_image_alt_comes_from_its_own_attribute() {
        let xhtml =
            r#"<body><img title="alt='Wrong description'" alt="Actual description"/></body>"#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 4>::new();
        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Actual description");
    }

    #[test]
    fn xhtml_sink_emits_styled_fragments() {
        let xhtml = "<body><h1>Chapter</h1><p>Hello <em>soft</em> <strong>bold</strong></p></body>";
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };

        xhtml_blocks_to_sink(xhtml, None, &mut sink).expect("xhtml parses");

        assert_eq!(
            sink.fragments[0],
            (
                "Chapter".into(),
                TextRole::Heading1,
                FontStyle::Bold,
                TextAlign::Center,
                true
            )
        );
        assert_eq!(
            sink.fragments[1],
            (
                "Hello ".into(),
                TextRole::Body,
                FontStyle::Regular,
                TextAlign::Justify,
                false
            )
        );
        assert_eq!(
            sink.fragments[2],
            (
                "soft".into(),
                TextRole::Body,
                FontStyle::Italic,
                TextAlign::Justify,
                false
            )
        );
        assert_eq!(
            sink.fragments[3],
            (
                " bold".into(),
                TextRole::Body,
                FontStyle::Bold,
                TextAlign::Justify,
                false
            )
        );
        assert_eq!(sink.fragments.len(), 4);
    }

    /// A paragraph whose last content is a style run terminates on a fragment
    /// carrying no text at all, because `</em>` flushes the words and `</p>`
    /// then flushes what is left, which is nothing.
    ///
    /// Sinks have to honour `paragraph_end` on that empty fragment or the next
    /// paragraph runs into this one. Both shipped sinks got it wrong the same
    /// way -- they reject empty text before reading the flag -- and neither
    /// lives anywhere the test suites reach: `fw` has no test modules and is
    /// excluded from the host runs, and `tools/preview` is its own workspace
    /// outside CI. So the contract they depend on is pinned here instead.
    #[test]
    fn a_paragraph_ending_in_a_style_run_still_terminates() {
        struct EveryFragment(StdVec<(std::string::String, bool)>);

        impl XhtmlBlockSink for EveryFragment {
            fn push_block(
                &mut self,
                text: &str,
                _role: TextRole,
                _style: FontStyle,
                _align: TextAlign,
                paragraph_end: bool,
                _logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                self.0.push((text.into(), paragraph_end));
                Ok(())
            }
        }

        for markup in [
            "<body><p>Charlie ends <em>italic</em></p><p>Delta follows.</p></body>",
            "<body><p>Golf ends <strong>bold</strong></p><p>Hotel follows.</p></body>",
        ] {
            let mut sink = EveryFragment(StdVec::new());
            xhtml_blocks_to_sink(markup, None, &mut sink).expect("xhtml parses");

            let words = sink
                .0
                .iter()
                .position(|(text, _)| text == "italic" || text == "bold");
            let words = words.expect("the style run is emitted");
            let next = sink
                .0
                .iter()
                .position(|(text, _)| text.starts_with("Delta") || text.starts_with("Hotel"))
                .expect("the following paragraph is emitted");

            // The style run does not end the paragraph; something between it
            // and the next paragraph must, and it carries no text.
            assert!(!sink.0[words].1, "{markup}: {:?}", sink.0);
            let terminator = sink.0[words + 1..next]
                .iter()
                .find(|(_, paragraph_end)| *paragraph_end)
                .unwrap_or_else(|| {
                    panic!("{markup}: nothing terminates the paragraph: {:?}", sink.0)
                });
            assert!(
                terminator.0.is_empty(),
                "{markup}: the terminator carries text, so a sink that drops empty \
                 fragments would still see it: {:?}",
                sink.0
            );
        }
    }

    #[test]
    fn xhtml_blocks_skip_head_style_and_script_text() {
        let xhtml = r#"
            <html>
              <head>
                <title>Not reader text</title>
                <style>body { font-family: serif; } .calibre { margin: 0; }</style>
                <script>console.log("skip");</script>
              </head>
              <body><p>Actual chapter text.</p></body>
            </html>
        "#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Actual chapter text.");
        assert_eq!(blocks[0].role, TextRole::Body);
        assert_eq!(blocks[0].align, TextAlign::Justify);
    }

    /// An unbroken run longer than the parser's block reaches the vec sink
    /// as a continuation after a block it has already filled, and a run
    /// longer than a vec block arrives at all: neither is cut short.
    #[test]
    fn xhtml_text_blocks_keep_text_past_a_full_block() {
        let mut xhtml = std::string::String::from("<p>");
        for index in 0..500 {
            xhtml.push(char::from(b'a' + (index % 26) as u8));
        }
        xhtml.push_str(" end.</p>");
        let mut blocks = heapless::Vec::<TextBlock<64>, 16>::new();

        xhtml_text_blocks_with_css(&xhtml, None, &mut blocks).expect("blocks fit");

        let joined: std::string::String = blocks.iter().map(|block| block.text.as_str()).collect();
        let expected = xhtml
            .strip_prefix("<p>")
            .and_then(|body| body.strip_suffix("</p>"))
            .expect("fixture has paragraph tags");
        assert_eq!(joined, expected, "lost text");
        assert!(blocks.iter().all(|block| block.role == TextRole::Body));
    }

    /// A vec block that fills at a space, whether the space fits and the
    /// next character does not or the space itself does not: the space
    /// still separates the two words once the blocks are joined.
    #[test]
    fn xhtml_text_blocks_keep_the_space_a_split_falls_on() {
        for paragraph in ["abcdefghijklmno pqrst", "abcdefghijklmnop qrst"] {
            let xhtml = std::format!("<p>{paragraph}</p>");
            let mut blocks = heapless::Vec::<TextBlock<16>, 8>::new();

            xhtml_text_blocks_with_css(&xhtml, None, &mut blocks).expect("blocks fit");

            assert_eq!(blocks.len(), 2, "{blocks:?}");
            let joined: std::string::String =
                blocks.iter().map(|block| block.text.as_str()).collect();
            assert_eq!(joined, paragraph);
        }
    }

    /// A paragraph longer than the parser's block reaches the vec sink in
    /// fragments, so a block that a split opened with a space can be the one
    /// a later fragment continues. Shifting the words moves every boundary;
    /// at none of them does a space go missing.
    #[test]
    fn xhtml_text_blocks_keep_spaces_across_parser_fragments() {
        for shift in 0..40 {
            let mut paragraph = std::string::String::new();
            for _ in 0..shift {
                paragraph.push('x');
            }
            for index in 0..200 {
                paragraph.push(' ');
                for _ in 0..=(index % 7) {
                    paragraph.push(char::from(b'a' + (index % 26) as u8));
                }
            }
            let paragraph = paragraph.trim_start();
            let xhtml = std::format!("<p>{paragraph}</p>");
            let mut blocks = heapless::Vec::<TextBlock<32>, 64>::new();

            xhtml_text_blocks_with_css(&xhtml, None, &mut blocks).expect("blocks fit");

            let joined: std::string::String =
                blocks.iter().map(|block| block.text.as_str()).collect();
            assert_eq!(joined, paragraph, "shift {shift}");
        }
    }

    #[test]
    fn xml_comments_hide_markup_without_swallowing_later_content() {
        let xhtml = r#"<body><p>Before</p><!-- don't treat > or <p>comment text</p> as content --><p>After</p></body>"#;
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(xhtml, None, &mut sink).unwrap();
        assert_eq!(
            sink.fragments
                .iter()
                .map(|item| item.0.as_str())
                .collect::<StdVec<_>>(),
            ["Before", "After"]
        );
    }

    #[test]
    fn streamed_xml_comments_hide_markup_without_swallowing_later_content() {
        let xhtml = r#"<body><p>Before</p><!-- don't treat > or <p>comment text</p> as content --><p>After</p></body>"#;
        for chunk_len in [1, 2, 3, 7, 1024] {
            let mut sink = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut sink)
                    .unwrap();
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut sink)
                .unwrap();
            assert_eq!(
                sink.fragments
                    .iter()
                    .map(|item| item.0.as_str())
                    .collect::<StdVec<_>>(),
                ["Before", "After"],
                "chunk size {chunk_len}"
            );
        }
    }

    #[test]
    fn xml_comments_can_exceed_tag_buffer_and_unterminated_ones_stay_hidden() {
        for closed in [false, true] {
            let mut xhtml = std::string::String::from("<body><p>Before</p><!--");
            xhtml.push_str(&"don't > render <p>this</p> ".repeat(100));
            if closed {
                xhtml.push_str("--><p>After</p></body>");
            }
            let mut whole = RecordingSink {
                fragments: StdVec::new(),
            };
            xhtml_blocks_to_sink(&xhtml, None, &mut whole).unwrap();
            assert_eq!(whole.fragments.len(), if closed { 2 } else { 1 });
            let mut streamed = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(3) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .unwrap();
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .unwrap();
            assert_eq!(streamed.fragments, whole.fragments);
        }
    }

    #[test]
    fn xhtml_blocks_skip_nav_and_hidden_content() {
        let xhtml = r#"
            <html>
              <body>
                <nav>Table of contents</nav>
                <p style="display:none">Hidden paragraph</p>
                <p>Visible text</p>
              </body>
            </html>
        "#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Visible text");
    }

    /// `hidden` is an attribute, bare or with any value, and only that: the
    /// word inside another attribute's value hides nothing.
    #[test]
    fn xhtml_blocks_hide_by_the_hidden_attribute_not_the_word() {
        let xhtml = r#"<body>
            <p hidden>gone</p>
            <p hidden="">gone</p>
            <p hidden="hidden">gone</p>
            <p class="note" hidden >gone</p>
            <p HIDDEN="until-found">gone</p>
            <p title="hidden gems">kept</p>
            <img src="d.jpg" alt="the hidden door"/>
            <p><a href="x.html" title="hidden">link text</a></p>
            <p class="hidden-ish">kept too</p>
        </body>"#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 16>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        let texts: StdVec<&str> = blocks.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(texts, ["kept", "the hidden door", "link text", "kept too"]);
    }

    /// Only the `style` attribute's declarations hide an element, and CSS
    /// reads them case-insensitively, with or without `!important`.
    #[test]
    fn xhtml_blocks_hide_by_style_declarations_not_the_words() {
        let xhtml = r#"<body>
            <p style="DISPLAY: None">gone</p>
            <p style="color: red; display:none !important">gone</p>
            <p style="Visibility:HIDDEN">gone</p>
            <p title="CSS example: display:none">kept</p>
            <p data-note="visibility: hidden">kept too</p>
            <p style="display: block">shown</p>
        </body>"#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 16>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        let texts: StdVec<&str> = blocks.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(texts, ["kept", "kept too", "shown"]);
    }

    /// A CSS comment reads as a space, wherever it falls and whatever it
    /// holds, and a declaration inside one declares nothing.
    #[test]
    fn xhtml_blocks_read_style_through_css_comments() {
        let xhtml = r#"<body>
            <p style="display:none/* comment */">gone</p>
            <p style="visibility:hidden/* comment */">gone</p>
            <p style="color: red; visibility:/* a; b: c */hidden">gone</p>
            <p style="/**/display/* x */ :/**/ none /* y */ !important">gone</p>
            <p style="display:none/* never closed">gone</p>
            <p style="/* display:none */ color: red">shown</p>
            <p style="display: /* none */ block">shown too</p>
            <p style="display:no/**/ne">split</p>
        </body>"#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 16>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        let texts: StdVec<&str> = blocks.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(texts, ["shown", "shown too", "split"]);
    }

    /// Text follows the cascade's winner: a later declaration overrides an
    /// earlier one, `!important` beats both, and a value CSS rejects changes
    /// nothing.
    #[test]
    fn xhtml_blocks_follow_the_winning_style_declaration() {
        let xhtml = r#"<body>
            <p style="display:none; display:block">shown</p>
            <p style="display:block; display:none">gone</p>
            <p style="display:none !important; display:block">gone</p>
            <p style="display:none; display:foo">gone</p>
            <p style="visibility:hidden; visibility:visible">visible</p>
            <p style="visibility:collapse">gone</p>
            <p style="display:none; display:var(--d)">substituted</p>
            <p style="display:none; all:initial">reset</p>
            <p style="all:unset; display:none">gone</p>
        </body>"#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 16>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        let texts: StdVec<&str> = blocks.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(texts, ["shown", "visible", "substituted", "reset"]);
    }

    /// A quoted string is literal, quoted with `'` or as `&quot;`: a `/*`,
    /// `;` or `:` inside it is text, and no string is a keyword.
    #[test]
    fn xhtml_blocks_read_style_strings_literally() {
        let xhtml = r#"<body>
            <p style="--marker:'/*';display:none">gone</p>
            <p style="--marker:&quot;/*&quot;;display:none">gone</p>
            <p style="content:'it\'s /*';visibility:hidden">gone</p>
            <p style="content:'a;display:none'">shown</p>
            <p style="display:'none'">quoted</p>
            <p style="--x:'unclosed&#10;display:none">bad string</p>
            <p style="display:none\9">escaped</p>
        </body>"#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 16>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        let texts: StdVec<&str> = blocks.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(texts, ["shown", "quoted", "bad string", "escaped"]);
    }

    #[test]
    fn xhtml_nested_hidden_subtrees_stay_hidden_until_the_outer_close() {
        let xhtml = r#"<body><div aria-hidden="true"><div>hidden inner</div><div/>hidden tail<span>more hidden</span></div><p>Visible</p></body>"#;
        let mut whole = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(xhtml, None, &mut whole).expect("whole document parses");
        assert_eq!(whole.fragments.len(), 1);
        assert_eq!(whole.fragments[0].0, "Visible");

        for chunk_len in [1, 2, 7, 64, 4096] {
            let mut streamed = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk parses");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("stream ends");
            assert_eq!(
                streamed.fragments, whole.fragments,
                "chunk size {chunk_len}"
            );
        }
    }

    #[test]
    fn xhtml_hidden_nesting_overflow_is_a_recoverable_error() {
        let mut parser = XhtmlBlockStreamParser::new(true);
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        parser
            .handle_start(r#"div aria-hidden="true""#, None, &mut sink)
            .unwrap();
        for _ in 1..u8::MAX {
            parser.handle_start("div", None, &mut sink).unwrap();
        }
        assert_eq!(
            parser.handle_start("div", None, &mut sink),
            Err(XhtmlError::NestingTooDeep)
        );
        assert!(sink.fragments.is_empty());
    }

    #[test]
    fn xhtml_sup_and_pre_nesting_overflow_fail_closed() {
        for tag in ["sup", "pre"] {
            let mut parser = XhtmlBlockStreamParser::new(true);
            let mut sink = RecordingSink {
                fragments: StdVec::new(),
            };
            for _ in 0..u8::MAX {
                parser.handle_start(tag, None, &mut sink).unwrap();
            }
            assert_eq!(
                parser.handle_start(tag, None, &mut sink),
                Err(XhtmlError::NestingTooDeep),
                "{tag} overflow"
            );
        }
    }

    #[test]
    fn vec_sink_preserves_preformatted_spaces_across_runs() {
        let mut blocks = heapless::Vec::<TextBlock<128>, 8>::new();
        xhtml_text_blocks_with_css(
            "<body><pre>a <em> b</em>\na <em>, b</em></pre></body>",
            None,
            &mut blocks,
        )
        .expect("pre parses");
        let texts: StdVec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts, ["a \u{a0}b", "a , b"]);
    }

    #[test]
    fn recording_sink_preserves_preformatted_space_across_inline_runs() {
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink("<body><pre>a <em> b</em></pre></body>", None, &mut sink)
            .expect("pre parses");
        let frags: StdVec<(&str, FontStyle, bool)> = sink
            .fragments
            .iter()
            .map(|(text, _, style, _, end)| (text.as_str(), *style, *end))
            .collect();
        assert_eq!(
            frags,
            [
                ("a ", FontStyle::Regular, false),
                ("\u{00A0}b", FontStyle::Italic, false),
            ]
        );
    }

    #[test]
    fn stylesheet_media_attribute_filters_non_screen_styles() {
        let xhtml = concat!(
            "<html><head>",
            "<link rel=\"stylesheet\" href=\"print.css\" media=\"print\"/>",
            "<link rel=\"stylesheet\" href=\"screen.css\" media=\"screen\"/>",
            "<link rel=\"stylesheet\" href=\"both.css\" media=\"print, screen\"/>",
            "<link rel=\"stylesheet\" href=\"all.css\" media=\"all\"/>",
            "<link rel=\"stylesheet\" href=\"neg.css\" media=\"not print\"/>",
            "<link rel=\"stylesheet\" href=\"plain.css\"/>",
            "<style media=\"print\">.sprint { display: none }</style>",
            "<style media=\"screen\">.sscreen { font-style: italic }</style>",
            "</head><body>",
            "<p class=\"p\">P</p>",
            "<p class=\"sc\">SC</p>",
            "<p class=\"b\">B</p>",
            "<p class=\"a\">A</p>",
            "<p class=\"n\">N</p>",
            "<p class=\"pl\">PL</p>",
            "<p class=\"sprint\">SP</p>",
            "<p class=\"sscreen\">SS</p>",
            "</body></html>",
        );
        let mut book = StyledBook::new(&[
            ("print.css", ".p { display: none }"),
            ("screen.css", ".sc { font-weight: bold }"),
            ("both.css", ".b { font-style: italic }"),
            ("all.css", ".a { text-align: center }"),
            ("neg.css", ".n { font-weight: bold }"),
            ("plain.css", ".pl { font-style: italic }"),
        ]);
        let found = book.chapter(xhtml);
        assert_eq!(texts(&found), ["P", "SC", "B", "A", "N", "PL", "SP", "SS"]);
        assert_eq!(found[1].style, FontStyle::Bold);
        assert_eq!(found[2].style, FontStyle::Italic);
        assert_eq!(found[3].align, TextAlign::Center);
        assert_eq!(found[4].style, FontStyle::Bold);
        assert_eq!(found[5].style, FontStyle::Italic);
        assert_eq!(found[7].style, FontStyle::Italic);
    }

    #[test]
    fn conditional_media_queries_are_skipped_conservatively() {
        let xhtml = concat!(
            "<html><head>",
            "<style media=\"screen and (min-width: 2000px)\">.c1 { display: none }</style>",
            "<style media=\"only screen and (min-width: 2000px)\">.c2 { display: none }</style>",
            "<style media=\"all and (prefers-color-scheme: dark)\">.c3 { display: none }</style>",
            "<style media=\"(min-width: 2000px)\">.c4 { display: none }</style>",
            "<style media=\"not print and (color)\">.c5 { display: none }</style>",
            "<style media=\"not (min-width: 2000px)\">.c6 { display: none }</style>",
            "<style media=\"screen and (min-width: 2000px), screen\">.c7 { font-weight: bold }</style>",
            "</head><body>",
            "<p class=\"c1\">C1</p>",
            "<p class=\"c2\">C2</p>",
            "<p class=\"c3\">C3</p>",
            "<p class=\"c4\">C4</p>",
            "<p class=\"c5\">C5</p>",
            "<p class=\"c6\">C6</p>",
            "<p class=\"c7\">C7</p>",
            "</body></html>",
        );
        let mut book = StyledBook::new(&[]);
        let found = book.chapter(xhtml);
        assert_eq!(texts(&found), ["C1", "C2", "C3", "C4", "C5", "C6", "C7"]);
        assert_eq!(found[6].style, FontStyle::Bold);
    }

    #[test]
    fn prose_preserves_collapsible_spaces_between_styled_spans() {
        let found = styled_paragraphs(
            ".x { font-style: italic }",
            concat!(
                "<p><span class=\"x\">New</span> <span class=\"x\">York</span></p>",
                "<p><span class=\"x\">New</span>  \n <span class=\"x\"> York</span></p>",
                "<p> <em>Hello</em></p>",
                "<p><span class=\"x\">New</span> <b></b> <span class=\"x\">York</span></p>",
            ),
        );
        assert_eq!(texts(&found), ["New York", "New York", "Hello", "New York"]);
    }

    #[test]
    fn visibility_hidden_is_inherited_and_restored_in_descendants() {
        let mut book = StyledBook::new(&[]);
        let xhtml = concat!(
            "<html><head><style>.quiet { visibility: hidden }</style></head>",
            "<body>",
            "<div class=\"quiet\"><p>Hidden</p><p><span style=\"visibility: visible\">Read this</span> after</p></div>",
            "<p style=\"visibility: hidden\">Skip <span style=\"visibility: visible\">Inline</span></p>",
            "</body></html>",
        );
        let found = book.chapter(xhtml);
        assert_eq!(texts(&found), ["Read this", "Inline"]);

        let hidden_body = concat!(
            "<html><head><style>.quiet { visibility: hidden }</style></head>",
            "<body class=\"quiet\"><p>Nope</p><p style=\"visibility: visible\">Shown</p></body></html>",
        );
        let found_body = book.chapter(hidden_body);
        assert_eq!(texts(&found_body), ["Shown"]);
    }

    #[test]
    fn css_preformatted_elements_preserve_initial_newline_while_pre_tag_drops_it() {
        let found = styled_paragraphs(
            ".prewrap { white-space: pre-wrap } .preline { white-space: pre-line }",
            "<pre>\nA</pre><p class=\"prewrap\">\nB</p><p class=\"preline\">\nC</p>",
        );
        assert_eq!(texts(&found), ["A", "\u{a0}", "B", "\u{a0}", "C"]);
    }

    #[test]
    fn element_depth_overflow_returns_nesting_too_deep() {
        let mut parser = XhtmlBlockStreamParser::new(true);
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        for _ in 0..u16::MAX {
            parser.handle_start("span", None, &mut sink).unwrap();
        }
        assert_eq!(
            parser.handle_start("span", None, &mut sink),
            Err(XhtmlError::NestingTooDeep)
        );
    }

    #[test]
    fn nonzero_unitless_margins_and_indents_do_not_overwrite_valid_rules() {
        let found = styled_paragraphs(
            ".a { margin-top: 2em; margin-top: 2; text-indent: 0; text-indent: 2 } \
             .b { margin-top: 2em; margin: 1em 2 }",
            "<p>One</p><p class=\"a\">Two</p><p>Mid</p><p class=\"b\">Three</p>",
        );
        assert_eq!(
            texts(&found),
            ["One", "* * *", "Two", "Mid", "* * *", "Three"]
        );
        assert!(found[2].unindented);
    }

    #[test]
    fn table_row_alignment_overrides_table_alignment_for_nested_paragraphs() {
        let xhtml = concat!(
            "<body><table style=\"text-align: center\">",
            "<tr style=\"text-align: right\"><td><p>Right</p></td></tr>",
            "<tr><td><p>Center</p></td></tr>",
            "</table></body>",
        );
        let found = styled_paragraphs("", xhtml);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].text, "Right");
        assert_eq!(found[0].align, TextAlign::Right);
        assert_eq!(found[1].text, "Center");
        assert_eq!(found[1].align, TextAlign::Center);
    }

    #[test]
    fn stored_zip_entries_with_mismatched_sizes_fail_across_all_readers() {
        let mut bytes = stored_zip(&[("stored.txt", b"hello".as_slice())]);
        // Flip compressed_size in both local header and central directory (keep uncompressed_size = 5).
        let lh = bytes.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
        bytes[lh + 18..lh + 22].copy_from_slice(&3u32.to_le_bytes());
        let cd = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        bytes[cd + 20..cd + 24].copy_from_slice(&3u32.to_le_bytes());

        let arch = ZipArchive::new(&bytes).unwrap();
        let entry = arch.find("stored.txt").unwrap();
        let mut out = [0u8; 16];
        assert_eq!(
            arch.read_entry(entry, &mut out),
            Err(ZipError::BadLocalHeader)
        );

        let mut tail = [0u8; 256];
        let mut zs = ZipStream::new(SliceReader { bytes: &bytes }, &mut tail).unwrap();
        let mut h = [0u8; 46];
        let mut n = [0u8; 64];
        let ze = zs.find_entry("stored.txt", &mut h, &mut n).unwrap();
        let mut inf = ZipInflateScratch::new();
        assert_eq!(
            zs.read_entry_streamed(ze, &mut [0u8; 16], &mut out, &mut inf),
            Err(ZipError::BadLocalHeader)
        );
        assert_eq!(
            zs.read_entry_prefix_streamed(ze, &mut [0u8; 16], &mut out, &mut inf),
            Err(ZipError::BadLocalHeader)
        );
        assert_eq!(
            zs.read_entry_to_sink(
                ze,
                &mut [0u8; 16],
                &mut [0u8; 16],
                &mut inf,
                &mut |_: &[u8]| Ok(())
            ),
            Err(ZipError::BadLocalHeader)
        );

        let mut ls = ZipLocalStream::new(SliceByteStream {
            bytes: &bytes,
            cursor: 0,
        });
        let le = ls.find_entry("stored.txt", &mut h, &mut n).unwrap();
        assert_eq!(
            ls.read_entry_streamed(le, &mut [0u8; 16], &mut out, &mut inf),
            Err(ZipError::BadLocalHeader)
        );
    }

    #[test]
    fn alignment_override_skips_closing_reset_when_frames_are_exhausted() {
        let xhtml = concat!(
            "<body>",
            "<div style=\"text-align: right\">",
            "<div style=\"text-align: right\">",
            "<div style=\"text-align: right\">",
            "<div style=\"text-align: right\">",
            "<div style=\"text-align: right\">",
            "<div style=\"text-align: right\">",
            "<div style=\"text-align: right\">",
            "<div style=\"text-align: right\">",
            "<p style=\"text-align: left\">Inside</p>",
            "<p>After</p>",
            "</div></div></div></div></div></div></div></div>",
            "</body>",
        );
        let found = styled_paragraphs("", xhtml);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].text, "Inside");
        assert_eq!(found[0].align, TextAlign::Right);
        assert_eq!(found[1].text, "After");
        assert_eq!(found[1].align, TextAlign::Right);
    }

    #[test]
    fn hidden_svg_suppresses_nested_image_and_scene_break_waits_for_visible_svg() {
        #[derive(Default)]
        struct SvgSink {
            show_svg: bool,
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for SvgSink {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                paragraph_end: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                if !text.is_empty() {
                    self.events
                        .push(std::format!("text {text:?} {paragraph_end}"));
                }
                Ok(())
            }
            fn push_svg_image(
                &mut self,
                href: &str,
                _: u32,
                scene_break_before: bool,
            ) -> Result<u32, XhtmlError> {
                if !self.show_svg {
                    return Ok(0);
                }
                if scene_break_before {
                    self.events
                        .push(std::string::String::from("break-before-svg"));
                }
                self.events.push(std::format!("svg {href:?}"));
                Ok(if scene_break_before { 7 } else { 1 })
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
        }

        let mut buf = [0u8; 1024];
        let mut rules = CssRules::new(&mut buf);

        // Hidden svg must not emit image; visible svg after pending break settles break first.
        let mut shown = SvgSink {
            show_svg: true,
            events: StdVec::new(),
        };
        xhtml_blocks_to_sink(
            "<html><head><style>.hide { display: none } .gap { margin-top: 2em }</style></head>\
             <body><p>Before</p><svg class=\"hide\"><image href=\"hidden.png\"/></svg>\
             <div class=\"gap\"><svg><image href=\"shown.png\"/></svg></div></body></html>",
            Some(&mut rules),
            &mut shown,
        )
        .expect("parses");
        assert_eq!(
            shown.events,
            [
                "text \"Before\" true",
                "break-before-svg",
                "svg \"shown.png\""
            ]
        );

        // When push_svg_image returns Ok(0) (missing image), the break stays pending for text.
        let mut missing = SvgSink {
            show_svg: false,
            events: StdVec::new(),
        };
        xhtml_blocks_to_sink(
            "<html><head><style>.hide { display: none } .gap { margin-top: 2em }</style></head>\
             <body><p>Before</p><div class=\"gap\"><svg><image href=\"gone.png\"/></svg></div>\
             <p>After</p></body></html>",
            Some(&mut rules),
            &mut missing,
        )
        .expect("parses");
        assert_eq!(
            missing.events,
            [
                "text \"Before\" true",
                "text \"* * *\" true",
                "text \"After\" true"
            ]
        );
    }

    #[test]
    fn streamed_tag_overflow_preserves_visibility_and_rejects_oversized_tag_name() {
        let long_title = "a".repeat(1200);
        let xhtml = std::format!(
            "<body><div style=\"visibility:hidden\">\
             <span title=\"{long_title}\">A</span>B\
             <em title=\"{long_title}\" />C</div><p>Visible</p></body>"
        );
        let found = styled_paragraphs("", &xhtml);
        assert_eq!(texts(&found), ["Visible"]);

        let long_name = "x".repeat(1200);
        let bad = std::format!("<body><{long_name}>Bad</{long_name}></body>");
        let mut tokenizer = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        let mut sink = ParagraphSink::default();
        assert_eq!(
            tokenizer.feed_xhtml_blocks(bad.as_bytes(), &mut parser, None, &mut sink),
            Err(XhtmlError::NestingTooDeep)
        );
    }

    #[test]
    fn ninth_nested_visibility_change_returns_nesting_too_deep() {
        let redundant = concat!(
            "<body>",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"visibility:hidden\">Hidden</span>Visible",
            "</span></span></span></span></span></span></span></span>",
            "<p>After</p></body>",
        );
        assert_eq!(texts(&paragraphs(redundant)), ["Visible", "After"]);

        let xhtml = concat!(
            "<body>",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:normal\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:normal\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:normal\">",
            "<span style=\"font-style:italic\">",
            "<span style=\"font-style:normal\">",
            "<span style=\"visibility:hidden\">Hidden</span>",
            "</span></span></span></span></span></span></span></span>",
            "<p>After</p></body>",
        );
        let mut sink = ParagraphSink::default();
        assert_eq!(
            xhtml_blocks_to_sink(xhtml, None, &mut sink),
            Err(XhtmlError::NestingTooDeep)
        );
    }

    #[test]
    fn svg_skips_hidden_child_image_before_forwarding_visible_image() {
        #[derive(Default)]
        struct SvgSink {
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for SvgSink {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                _: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                if !text.is_empty() {
                    self.events.push(std::format!("text {text:?}"));
                }
                Ok(())
            }
            fn push_svg_image(
                &mut self,
                href: &str,
                _: u32,
                scene_break_before: bool,
            ) -> Result<u32, XhtmlError> {
                if scene_break_before {
                    self.events.push(std::string::String::from("break"));
                }
                self.events.push(std::format!("svg {href:?}"));
                Ok(1)
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
        }
        let mut buf = [0u8; 1024];
        let mut rules = CssRules::new(&mut buf);
        let mut sink = SvgSink::default();
        xhtml_blocks_to_sink(
            "<html><head><style>.gap { margin-top: 2em }</style></head>\
             <body><p>Before</p><div class=\"gap\"><svg>\
             <image style=\"display:none\" href=\"hidden1.png\"/>\
             <image style=\"visibility:hidden\" href=\"hidden2.png\"/>\
             <image href=\"visible.png\"/>\
             </svg></div></body></html>",
            Some(&mut rules),
            &mut sink,
        )
        .expect("parses");
        assert_eq!(
            sink.events,
            ["text \"Before\"", "break", "svg \"visible.png\""]
        );
    }

    #[test]
    fn visibility_hidden_list_item_advances_ordered_counter_without_marker() {
        let found = styled_paragraphs(
            "",
            "<body><ol><li style=\"visibility:hidden\">A</li><li style=\"display:none\">Skip</li><li>B</li></ol></body>",
        );
        assert_eq!(texts(&found), ["2. B"]);
    }

    #[test]
    fn blockquote_inherits_parent_alignment_before_defaulting_left() {
        let found = styled_paragraphs(
            "",
            "<body><div style=\"text-align:right\"><blockquote>RightQuote</blockquote></div>\
             <blockquote>DefaultQuote</blockquote></body>",
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].text, "RightQuote");
        assert_eq!(found[0].align, TextAlign::Right);
        assert_eq!(found[1].text, "DefaultQuote");
        assert_eq!(found[1].align, TextAlign::Left);
    }

    #[test]
    fn pre_line_collapses_spaces_across_inline_style_boundaries() {
        let runs = styled_runs(
            "",
            "<body><p style=\"white-space:pre-line\">A <em> B</em></p></body>",
        );
        assert_eq!(
            runs,
            [
                (
                    std::string::String::from("A "),
                    FontStyle::Regular,
                    TextAlign::Justify
                ),
                (
                    std::string::String::from("B"),
                    FontStyle::Italic,
                    TextAlign::Justify
                ),
            ]
        );
    }

    #[test]
    fn inline_image_starts_preformatted_line_content() {
        #[derive(Default)]
        struct PreInlineSink {
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for PreInlineSink {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                paragraph_end: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                if !text.is_empty() {
                    self.events
                        .push(std::format!("block {text:?} {paragraph_end}"));
                }
                Ok(())
            }
            fn push_image_with_break(
                &mut self,
                src: &str,
                _: Option<&str>,
                _: bool,
                offset: u32,
                scene_break_before: bool,
                context: Option<ImageContext>,
            ) -> Result<(u32, bool), XhtmlError> {
                let mut img_offset = offset;
                let mut prefix_taken = 0u32;
                if scene_break_before {
                    self.push_block(
                        "* * *",
                        TextRole::Body,
                        FontStyle::Regular,
                        TextAlign::Center,
                        true,
                        img_offset,
                    )?;
                    let break_taken = crate::anchor::block_stream_len("* * *".len());
                    prefix_taken += break_taken;
                    img_offset += break_taken;
                }
                if let Some(pre) = context.filter(|pre| pre.leading_spaces > 0) {
                    let pre_taken = emit_pre_leading_spaces(
                        self,
                        pre.leading_spaces,
                        pre.role,
                        pre.style,
                        pre.align,
                        img_offset,
                    )?;
                    prefix_taken += pre_taken;
                }
                self.events.push(std::format!("img {src:?}"));
                Ok((prefix_taken + 1, true))
            }
            fn wants_inline_images(&self) -> bool {
                true
            }
        }
        let mut sink = PreInlineSink::default();
        xhtml_blocks_to_sink(
            "<body><pre><img src=\"a.png\"/>  X\n<img src=\"b.png\"/>\n</pre></body>",
            None,
            &mut sink,
        )
        .expect("parses");
        assert_eq!(
            sink.events,
            ["img \"a.png\"", "block \" \\u{a0}X\" true", "img \"b.png\"",]
        );
    }

    #[test]
    fn pre_leading_spaces_wait_for_visible_inline_image() {
        use crate::image::paragraph::{ImageLookup, ImageParagraphSink, Lookup};
        use crate::image::token::ContentImage;

        struct TestLookup;
        impl ImageLookup for TestLookup {
            fn look_up(&mut self, src: &str) -> Lookup {
                if src == "ok.png" {
                    Lookup::Shown {
                        image: ContentImage {
                            slot: 1,
                            width: 10,
                            height: 10,
                        },
                        inline: true,
                    }
                } else {
                    Lookup::Missing
                }
            }
        }

        #[derive(Default)]
        struct LogSink {
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for LogSink {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                paragraph_end: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                if !text.is_empty() {
                    self.events
                        .push(std::format!("block {text:?} {paragraph_end}"));
                }
                Ok(())
            }
            fn push_inline_image(
                &mut self,
                image: ContentImage,
                leading_space: bool,
                _: bool,
                _: TextMode,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                _: u32,
            ) -> Result<(), XhtmlError> {
                self.events
                    .push(std::format!("inline {} space={leading_space}", image.slot));
                Ok(())
            }
        }

        let run = |xhtml: &str| {
            let mut log = LogSink::default();
            let mut lookup = TestLookup;
            let mut scratch = [0u8; 512];
            let mut sink = ImageParagraphSink::new(&mut log, &mut lookup, &mut scratch);
            let mut css_buf = [0u8; 512];
            let mut rules = CssRules::new(&mut css_buf);
            rules.begin_chapter(true);
            xhtml_blocks_to_sink(xhtml, Some(&mut rules), &mut sink).expect("parses");
            sink.finish().expect("finishes");
            log.events
        };

        // Invisible image alone in `<pre>` emits neither NBSP nor a phantom break.
        assert_eq!(
            run("<body><pre> <img src=\"gone.png\" alt=\"\"/></pre><p style=\"margin-top:2em\">First.</p></body>"),
            ["block \"First.\" true"]
        );
        // Invisible image before text leaves the leading NBSP ahead of the text.
        assert_eq!(
            run("<body><pre> <img src=\"gone.png\" alt=\"\"/>Hello</pre></body>"),
            ["block \"\\u{a0}Hello\" true"]
        );
        // Visible inline image emits break, then leading NBSPs, then image, then text.
        assert_eq!(
            run("<body><p>Prev</p><p style=\"margin-top:2em;white-space:pre\">  <img src=\"ok.png\"/>Hello</p></body>"),
            [
                "block \"Prev\" true",
                "block \"* * *\" true",
                "block \"\\u{a0}\\u{a0}\" false",
                "inline 1 space=false",
                "block \"Hello\" true",
            ]
        );
    }

    #[test]
    fn pre_leading_spaces_overflow_returns_too_many_runs() {
        let mut xhtml = std::string::String::from("<body><pre>");
        xhtml.extend(core::iter::repeat_n(' ', usize::from(u16::MAX) + 1));
        xhtml.push_str("X</pre></body>");
        let mut sink = ParagraphSink::default();
        assert_eq!(
            xhtml_blocks_to_sink(&xhtml, None, &mut sink),
            Err(XhtmlError::TooManyRuns)
        );
    }

    #[test]
    fn self_closing_scene_separator_matches_explicitly_closed_form() {
        let mid = styled_paragraphs(
            "",
            "<p style=\"margin-top:2em\">A</p><p style=\"margin:2em\"/><p>B</p>",
        );
        assert_eq!(texts(&mid), ["A", "* * *", "B"]);

        let leading = styled_paragraphs("", "<p style=\"margin:2em\"/><p>First</p>");
        assert_eq!(texts(&leading), ["First"]);

        let trailing = styled_paragraphs("", "<p>Last</p><p style=\"margin:2em\"/>");
        assert_eq!(texts(&trailing), ["Last"]);
    }

    #[test]
    fn non_inline_missing_image_preserves_deferred_pre_indentation() {
        let run = |body: &str| {
            let mut css_buf = [0u8; 512];
            let mut rules = CssRules::new(&mut css_buf);
            rules.begin_chapter(true);
            let mut sink = ParagraphSink::default();
            xhtml_blocks_to_sink(body, Some(&mut rules), &mut sink).expect("parses");
            sink.done
                .into_iter()
                .map(|block| block.text)
                .collect::<StdVec<_>>()
        };

        assert_eq!(
            run("<body><pre>  <img src=\"gone.png\" alt=\"\"/>Hello</pre></body>"),
            ["\u{a0}\u{a0}Hello"]
        );
        assert_eq!(
            run("<body><pre>  <img src=\"gone.png\" alt=\"\"/></pre><p style=\"margin-top:2em\">First.</p></body>"),
            ["First."]
        );
        assert_eq!(
            run("<body><pre>  <img src=\"gone.png\" alt=\"Logo\"/>Hello</pre></body>"),
            ["Logo", "Hello"]
        );
        assert_eq!(
            run("<body><pre>Alpha<img src=\"gone.png\" alt=\"\"/>\nBeta</pre></body>"),
            ["Alpha", "Beta"]
        );
        assert_eq!(
            run("<body><pre><em>Alpha</em><img src=\"gone.png\" alt=\"\"/>\nBeta</pre></body>"),
            ["Alpha", "Beta"]
        );
        assert_eq!(
            run("<body><pre>Alpha<img src=\"gone.png\" alt=\"\"/>Omega</pre></body>"),
            ["AlphaOmega"]
        );
        assert_eq!(
            run("<body><p style=\"white-space:pre-line\">Alpha<img src=\"gone.png\" alt=\"\"/>\nBeta</p></body>"),
            ["Alpha", "Beta"]
        );
    }

    #[test]
    fn media_query_rejects_nbsp_whitespace_around_screen() {
        let found = styled_paragraphs(
            "",
            "<html><head><style media=\"screen\u{a0}\">.x { display: none }</style></head>\
             <body><p class=\"x\">Visible</p></body></html>",
        );
        assert_eq!(texts(&found), ["Visible"]);
    }

    #[test]
    fn explicit_css_alignment_overrides_centering_heuristics() {
        let found = styled_paragraphs(
            "",
            "<body><p class=\"title\" style=\"text-align:right\">Heading</p>\
             <table style=\"margin-left:auto;margin-right:auto;text-align:right\">\
             <tr><td>Cell</td></tr></table></body>",
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].align, TextAlign::Right);
        assert_eq!(found[1].align, TextAlign::Right);
    }

    #[test]
    fn oversized_link_does_not_allow_preceding_style_to_beat_later_linked_sheet() {
        let mut book = StyledBook::new(&[("b.css", ".note { display: block }")]);
        let long_href = "a".repeat(260);
        let xhtml = std::format!(
            "<html><head><link rel=\"stylesheet\" href=\"{long_href}\"/>\
             <style>.note {{ display: none }}</style>\
             <link rel=\"stylesheet\" href=\"b.css\"/></head>\
             <body><p class=\"note\">Kept</p></body></html>"
        );
        assert_eq!(texts(&book.chapter(&xhtml)), ["Kept"]);
    }

    #[test]
    fn streamed_links_keep_only_complete_stylesheet_attributes() {
        let long = "x".repeat(1200);
        let mut book = StyledBook::new(&[("b.css", ".note { display:block }")]);
        for attrs in [
            std::format!("rel='stylesheet' href='b.css' title='{long}'"),
            std::format!("title='{long}' rel='stylesheet' href='b.css'"),
        ] {
            let head = std::format!("<style>.note {{ display:none }}</style><link {attrs}/>");
            let chapter = chapter_with_head(&head, "<p class='note'>Kept</p>");
            assert_eq!(texts(&book.chapter(&chapter)), ["Kept"]);
        }
        for attrs in [
            std::format!("title='{long}' media='print'"),
            std::format!("title='{long}' disabled='true'"),
            std::format!("media='print{long}'"),
            std::format!("type='text/plain{long}'"),
        ] {
            let mut book = StyledBook::new(&[("b.css", "p { display:none }")]);
            let head = std::format!("<link rel='stylesheet' href='b.css' {attrs}/>");
            assert_eq!(
                texts(&book.chapter(&chapter_with_head(&head, "<p>Kept</p>"))),
                ["Kept"]
            );
            assert_eq!(book.loads, 0);
        }
    }

    #[test]
    fn markup_interrupts_preformatted_crlf_and_opening_newline() {
        for boundary in ["<!-- note -->", "<em/>", "<em></em>", "<?note a > b?>"] {
            let body = std::format!("<pre>{boundary}\nA\r{boundary}\nB</pre>");
            assert_eq!(
                texts(&styled_paragraphs("", &body)),
                ["\u{a0}", "A", "\u{a0}", "B"]
            );
        }
        assert_eq!(
            texts(&styled_paragraphs("", "<pre>\r\nA\r\nB</pre>")),
            ["A", "B"]
        );
        assert_eq!(
            texts(&styled_paragraphs("", "<pre><em>A\r</em>\nB</pre>")),
            ["A", "\u{a0}", "B"]
        );
    }

    #[test]
    fn table_spacing_is_inherited_and_row_overrides_are_scoped() {
        let body = "<table style='white-space:pre-line'><tr><td>A\nB</td></tr>\
            <tr style='white-space:normal'><td>C\nD</td></tr><tr><td>E\nF</td></tr></table><p>G\nH</p>";
        assert_eq!(
            texts(&styled_paragraphs("", body)),
            ["A", "B", "C D", "E", "F", "G H"]
        );
    }

    #[test]
    fn exhausted_style_frames_do_not_apply_one_side_of_a_margin() {
        for (depth, expected) in [
            (7, &["First", "* * *", "Middle", "End", "* * *", "Last"][..]),
            (8, &["First", "Middle", "End", "Last"][..]),
        ] {
            let body = std::format!(
                "<p>First</p>{}<p style='margin-top:2em'>Middle</p>\
                <p style='margin-bottom:2em'>End</p>{}<p>Last</p>",
                "<div style='text-align:right'>".repeat(depth),
                "</div>".repeat(depth)
            );
            assert_eq!(texts(&styled_paragraphs("", &body)), expected);
        }
        let body = std::format!(
            "<p>First</p>{}<p style='margin:2em'/>{}<p>Last</p>",
            "<div style='text-align:right'>".repeat(8),
            "</div>".repeat(8)
        );
        assert_eq!(
            texts(&styled_paragraphs("", &body)),
            ["First", "* * *", "Last"]
        );
    }

    #[test]
    fn overflow_only_considers_relevant_important_overrides() {
        let tag = "p style='display:none;visibility:hidden'";
        for (selector, hidden) in [
            ("h1", true),
            ("h1.note", true),
            (".note", false),
            ("p.note", false),
            ("p", false),
        ] {
            let mut buf = [0u8; 2048];
            let mut rules = CssRules::new(&mut buf);
            rules.begin_chapter(true);
            rules.feed(
                std::format!(
                    "{selector} {{display:block!important; visibility:visible!important}}"
                )
                .as_bytes(),
            );
            rules.end_sheet();
            assert!(rules.begin_body(true));
            let style = element_style_for(tag, Some(&rules), true);
            assert_eq!(style.display_none(), hidden, "{selector}");
            assert_eq!(style.visibility() == Some(true), hidden, "{selector}");
        }
    }

    #[test]
    fn oversized_style_tag_in_head_is_skipped_rather_than_dropping_attributes() {
        let long_title = "a".repeat(1100);
        let xhtml = std::format!(
            "<html><head><style media=\"print\" title=\"{long_title}\">.x {{ display: none }}</style></head>\
             <body><p class=\"x\">Readable</p></body></html>"
        );
        let found = styled_paragraphs("", &xhtml);
        assert_eq!(texts(&found), ["Readable"]);
    }

    #[test]
    fn visibility_inherit_and_unset_preserve_hidden_ancestor_state() {
        let mut book = StyledBook::new(&[(
            "s.css",
            ".show { visibility: visible } .hid { visibility: hidden }",
        )]);
        let found = book.chapter(
            "<html><head><link rel=\"stylesheet\" href=\"s.css\"/></head><body>\
             <div style=\"visibility:hidden\">\
             <p style=\"visibility:inherit\">HiddenInherit</p>\
             <p style=\"visibility:unset\">HiddenUnset</p>\
             <p style=\"all:inherit\">HiddenAllInherit</p>\
             <p style=\"all:unset\">HiddenAllUnset</p>\
             <p class=\"show\" style=\"visibility:inherit\">HiddenOverride</p>\
             <p style=\"visibility:visible\">VisibleExplicit</p>\
             <p style=\"visibility:initial\">VisibleInitial</p>\
             <p style=\"all:initial\">VisibleAllInitial</p>\
             </div>\
             <p style=\"visibility:inherit\">TopInherit</p>\
             </body></html>",
        );
        assert_eq!(
            texts(&found),
            [
                "VisibleExplicit",
                "VisibleInitial",
                "VisibleAllInitial",
                "TopInherit",
            ]
        );
    }

    #[test]
    fn svg_visibility_restoration_and_ancestor_display_hiding() {
        #[derive(Default)]
        struct SvgSink {
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for SvgSink {
            fn push_block(
                &mut self,
                _: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                _: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                Ok(())
            }
            fn push_svg_image(&mut self, href: &str, _: u32, _: bool) -> Result<u32, XhtmlError> {
                self.events.push(std::format!("svg {href:?}"));
                Ok(1)
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
        }
        let mut sink = SvgSink::default();
        let xhtml = concat!(
            "<body>",
            "<svg style=\"visibility:hidden\"><image href=\"still-hidden.png\"/><image style=\"visibility:visible\" href=\"cover.png\"/></svg>",
            "<svg><g style=\"display:none\"><image style=\"visibility:visible\" href=\"disp-none.png\"/></g><image href=\"after-g.png\"/></svg>",
            "<svg><g style=\"visibility:hidden\"><image href=\"g-hidden.png\"/></g><image href=\"after-vis.png\"/></svg>",
            "<svg><g style=\"visibility:hidden\"><image style=\"visibility:visible\" href=\"restored.png\"/></g></svg>",
            "</body>",
        );
        xhtml_blocks_to_sink(xhtml, None, &mut sink).expect("parses");
        assert_eq!(
            sink.events,
            [
                "svg \"cover.png\"",
                "svg \"after-g.png\"",
                "svg \"after-vis.png\"",
                "svg \"restored.png\"",
            ]
        );
    }

    #[test]
    fn pre_tag_strips_leading_newline_even_when_body_sets_white_space_normal() {
        let mut book = StyledBook::new(&[("s.css", "body { white-space: normal }")]);
        let found = book.chapter(
            "<html><head><link rel=\"stylesheet\" href=\"s.css\"/></head>\
             <body><pre>\nword\nnext\n</pre></body></html>",
        );
        assert_eq!(texts(&found), ["word", "next"]);

        let css_pre = book.chapter(
            "<html><head><link rel=\"stylesheet\" href=\"s.css\"/></head>\
             <body><div style=\"white-space: pre\">\nword\nnext\n</div></body></html>",
        );
        assert_eq!(texts(&css_pre), ["\u{a0}", "word", "next"]);
    }

    #[test]
    fn oversized_body_element_ignores_truncated_style_and_bare_tag_hiding() {
        let long_title = "a".repeat(1100);
        let xhtml = std::format!(
            "<html><head><style>body {{ display: none }} p {{ display: none }}</style></head>\
             <body style=\"display:block\" title=\"{long_title}\">\
             <p style=\"display:block\" title=\"{long_title}\">Visible.</p>\
             <p style=\"display:block\">Also visible.</p>\
             </body></html>"
        );
        let mut buf = [0u8; 1024];
        let mut rules = CssRules::new(&mut buf);
        let mut loaded = false;
        let streamed = loop {
            let mut sink = ParagraphSink::default();
            let mut tok = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            rules.begin_chapter(!loaded);
            match xhtml.as_bytes().chunks(5).try_for_each(|c| {
                tok.feed_xhtml_blocks(c, &mut parser, Some(&mut rules), &mut sink)
            }) {
                Ok(()) => {
                    tok.finish_xhtml_blocks(&mut parser, &mut sink)
                        .expect("finishes");
                    break sink;
                }
                Err(XhtmlError::StylesheetsWanted) => loaded = true,
                Err(err) => panic!("{err:?}"),
            }
        };
        assert_eq!(texts(&streamed.done), ["Visible.", "Also visible."]);
    }

    #[test]
    fn oversized_tag_retains_complete_class_override_over_inline_hide() {
        let long_title = "a".repeat(1100);
        let xhtml = std::format!(
            "<html><head><style>\
             .show {{ display: block !important }}\
             .nimp {{ display: block }}\
             .vis {{ visibility: visible !important }}\
             .nvis {{ visibility: visible }}\
             p.taghide {{ display: none !important }}\
             </style></head><body>\
             <p class=\"show\" style=\"display:none\" title=\"{long_title}\">ShownByImportantClass</p>\
             <p style=\"display:none\" class=\"show\" title=\"{long_title}\">ShownInlineBeforeClass</p>\
             <p class=\"nimp\" style=\"display:none\" title=\"{long_title}\">HiddenNonImportantClass</p>\
             <p style=\"display:none !important\" class=\"show\" title=\"{long_title}\">HiddenByImportantInline</p>\
             <p style=\"display:none\" title=\"{long_title}\" class=\"show\">TruncatedClassMayShow</p>\
             <p class=\"vis\" style=\"visibility:hidden\" title=\"{long_title}\">VisibleByImportantClass</p>\
             <p class=\"nvis\" style=\"visibility:hidden\" title=\"{long_title}\">HiddenVisNonImportant</p>\
             <p class=\"taghide\" style=\"display:block\" title=\"{long_title}\">HiddenImportantClassBeforeInline</p>\
             <p class=\"show\" style=\"display:none\" title=\"{long_title}\">StillShown</p>\
             </body></html>"
        );
        let mut buf = [0u8; 2048];
        let mut rules = CssRules::new(&mut buf);
        let mut loaded = false;
        let streamed = loop {
            let mut sink = ParagraphSink::default();
            let mut tok = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            rules.begin_chapter(!loaded);
            match xhtml.as_bytes().chunks(5).try_for_each(|c| {
                tok.feed_xhtml_blocks(c, &mut parser, Some(&mut rules), &mut sink)
            }) {
                Ok(()) => {
                    tok.finish_xhtml_blocks(&mut parser, &mut sink)
                        .expect("finishes");
                    break sink;
                }
                Err(XhtmlError::StylesheetsWanted) => loaded = true,
                Err(err) => panic!("{err:?}"),
            }
        };
        assert_eq!(
            texts(&streamed.done),
            [
                "ShownByImportantClass",
                "ShownInlineBeforeClass",
                "TruncatedClassMayShow",
                "VisibleByImportantClass",
                "StillShown",
            ]
        );

        #[derive(Default)]
        struct SvgSink {
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for SvgSink {
            fn push_block(
                &mut self,
                _: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                _: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                Ok(())
            }
            fn push_svg_image(&mut self, href: &str, _: u32, _: bool) -> Result<u32, XhtmlError> {
                self.events.push(std::format!("svg {href:?}"));
                Ok(1)
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
        }
        let svg_xhtml = std::format!(
            "<html><head><style>.show {{ display: block !important }}</style></head>\
             <body><svg><g class=\"show\" style=\"display:none\" title=\"{long_title}\">\
             <image href=\"kept.png\"/></g></svg></body></html>"
        );
        let mut svg_rules_buf = [0u8; 1024];
        let mut svg_rules = CssRules::new(&mut svg_rules_buf);
        let mut svg_loaded = false;
        let svg_sink = loop {
            let mut sink = SvgSink::default();
            let mut tok = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            svg_rules.begin_chapter(!svg_loaded);
            match svg_xhtml.as_bytes().chunks(5).try_for_each(|c| {
                tok.feed_xhtml_blocks(c, &mut parser, Some(&mut svg_rules), &mut sink)
            }) {
                Ok(()) => {
                    tok.finish_xhtml_blocks(&mut parser, &mut sink)
                        .expect("finishes");
                    break sink;
                }
                Err(XhtmlError::StylesheetsWanted) => svg_loaded = true,
                Err(err) => panic!("{err:?}"),
            }
        };
        assert_eq!(svg_sink.events, ["svg \"kept.png\""]);
    }

    #[test]
    fn default_sink_push_image_with_break_skips_break_for_empty_alt() {
        #[derive(Default)]
        struct MinimalSink {
            blocks: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for MinimalSink {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                _: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                if !text.trim().is_empty() {
                    self.blocks.push(text.into());
                }
                Ok(())
            }
        }
        let mut buf = [0u8; 1024];
        let mut rules = CssRules::new(&mut buf);
        for (body, expected) in [
            (
                "<p>Before</p><p class=\"gap\"><img src=\"gone.png\" alt=\"\"/></p>",
                &["Before"][..],
            ),
            (
                "<p>Before</p><p class=\"gap\"><img src=\"lrm.png\" alt=\"\u{200E}\"/></p>",
                &["Before", "\u{200e}"][..],
            ),
            (
                "<p>Before</p><p class=\"gap\"><img src=\"gone.png\" alt=\"\"/></p><p>Mid</p>",
                &["Before", "* * *", "Mid"][..],
            ),
            (
                "<p>Before</p><p class=\"gap\"><img src=\"ok.png\" alt=\"Shown\"/></p>",
                &["Before", "* * *", "Shown"][..],
            ),
            (
                "<p>Before</p><p class=\"gap\"><img src=\"missing.png\"/></p>",
                &["Before", "* * *", "[Image]"][..],
            ),
        ] {
            let xhtml = std::format!(
                "<html><head><style>.gap {{ margin-top: 2em }}</style></head><body>{body}</body></html>"
            );
            rules.begin_chapter(true);
            let mut sink = MinimalSink::default();
            xhtml_blocks_to_sink(&xhtml, Some(&mut rules), &mut sink).expect("parses");
            assert_eq!(sink.blocks, expected, "{body}");
        }
    }

    #[test]
    fn media_queries_ignore_css_comments_without_splitting_inside_them() {
        assert!(!media_applies(Some("print /* print, screen, or audio */")));
        assert!(!media_applies(Some("print /* unclosed, screen")));
        assert!(!media_applies(Some("scr/* comment */een")));
        assert!(!media_applies(Some(",")));
        assert!(media_applies(Some("only/* comment */screen")));
        assert!(media_applies(Some("print, /* c */ screen")));
        assert!(media_applies(Some("/* only comment */")));
        assert!(media_applies(Some("/* (min-width: 2000px) */ screen")));
        assert!(!media_applies(Some("(unknown: a, screen, b)")));
        assert!(!media_applies(Some("(unknown: 'a), screen, (b')")));
        assert!(!media_applies(Some(r"(unknown: a\), screen, b)")));
        assert!(!media_applies(Some(r"(unknown: \), screen)")));
        assert!(!media_applies(Some(r"print\, screen")));
        assert!(media_applies(Some(r"(unknown: a\), b), screen")));
        assert!(media_applies(Some("(unknown: a, b), screen")));
        assert!(media_applies(Some("print, screen")));
    }

    #[test]
    fn css_type_rejects_nonempty_type_with_empty_mime_essence() {
        assert!(css_type_applies(None));
        assert!(css_type_applies(Some("")));
        assert!(css_type_applies(Some("   ")));
        assert!(css_type_applies(Some("text/css")));
        assert!(css_type_applies(Some("text/css; charset=utf-8")));
        assert!(!css_type_applies(Some("; charset=utf-8")));
        assert!(!css_type_applies(Some("text/plain")));
    }

    #[test]
    fn oversized_img_tag_does_not_emit_placeholder_or_advance_offset() {
        let long_title = "a".repeat(1100);
        let xhtml = std::format!(
            "<html><body><p>Before</p><img src=\"pic.png\" alt=\"Photo\" title=\"{long_title}\"/><p>After</p></body></html>"
        );
        let mut sink = ParagraphSink::default();
        let mut tok = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        xhtml
            .as_bytes()
            .chunks(7)
            .try_for_each(|c| tok.feed_xhtml_blocks(c, &mut parser, None, &mut sink))
            .expect("parses");
        tok.finish_xhtml_blocks(&mut parser, &mut sink)
            .expect("finishes");
        assert_eq!(texts(&sink.done), ["Before", "After"]);
    }

    #[test]
    fn oversized_svg_hidden_group_still_hides_nested_image() {
        #[derive(Default)]
        struct SvgSink {
            events: StdVec<std::string::String>,
        }
        impl XhtmlBlockSink for SvgSink {
            fn push_block(
                &mut self,
                _: &str,
                _: TextRole,
                _: FontStyle,
                _: TextAlign,
                _: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                Ok(())
            }
            fn push_svg_image(&mut self, href: &str, _: u32, _: bool) -> Result<u32, XhtmlError> {
                self.events.push(std::format!("svg {href:?}"));
                Ok(1)
            }
            fn wants_svg_images(&self) -> bool {
                true
            }
        }
        let long_title = "a".repeat(1100);
        let xhtml = std::format!(
            "<body>\
             <svg><g aria-hidden=\"true\" title=\"{long_title}\"><image href=\"hidden.png\"/></g><image href=\"visible.png\"/></svg>\
             <svg><image href=\"too-long.png\" title=\"{long_title}\"/><image href=\"after-long.png\"/></svg>\
             </body>"
        );
        let mut whole = SvgSink::default();
        xhtml_blocks_to_sink(&xhtml, None, &mut whole).expect("whole parses");
        let mut streamed = SvgSink::default();
        let mut tok = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        for chunk in xhtml.as_bytes().chunks(5) {
            tok.feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                .expect("stream parses");
        }
        tok.finish_xhtml_blocks(&mut parser, &mut streamed)
            .expect("finishes");
        assert_eq!(
            whole.events,
            ["svg \"visible.png\"", "svg \"too-long.png\""]
        );
        assert_eq!(
            streamed.events,
            ["svg \"visible.png\"", "svg \"after-long.png\""]
        );
    }

    #[test]
    fn pre_tag_strips_newline_only_before_inner_element_or_comment_and_honors_hidden_overflow() {
        let found = styled_paragraphs("", "<pre><em>\nX</em></pre>");
        assert_eq!(texts(&found), ["\u{a0}", "X"]);

        let comment_lf = styled_paragraphs("", "<pre><!-- note -->\nX</pre>");
        assert_eq!(texts(&comment_lf), ["\u{a0}", "X"]);

        let comment_crlf = styled_paragraphs("", "<pre><!-- note -->\r\nX</pre>");
        assert_eq!(texts(&comment_crlf), ["\u{a0}", "X"]);

        let immediate = styled_paragraphs("", "<pre>\n<em>X</em></pre><pre>\r\n<em>Y</em></pre>");
        assert_eq!(texts(&immediate), ["X", "Y"]);

        let long_title = "a".repeat(1100);
        let padded_hidden = std::format!("{}hidden", "a".repeat(1100));
        let xhtml = std::format!(
            "<html><body>\
             <p hidden=\"hidden\" title=\"{long_title}\">Hidden.</p>\
             <p title=\"{padded_hidden}\">Visible.</p>\
             </body></html>"
        );
        let mut sink = ParagraphSink::default();
        let mut tok = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        xhtml
            .as_bytes()
            .chunks(11)
            .try_for_each(|c| tok.feed_xhtml_blocks(c, &mut parser, None, &mut sink))
            .expect("parses");
        tok.finish_xhtml_blocks(&mut parser, &mut sink)
            .expect("finishes");
        assert_eq!(texts(&sink.done), ["Visible."]);
    }

    #[test]
    fn preformatted_invisible_chars_do_not_alter_tabs_or_blank_lines() {
        let lrm_tab = styled_paragraphs("", "<pre>&#x200E;\tX</pre>");
        assert_eq!(texts(&lrm_tab), ["\u{a0}\u{a0}\u{a0}\u{a0}X"]);

        let lrm_blank = styled_paragraphs("", "<pre>A\n&#x200E;\nB</pre>");
        assert_eq!(texts(&lrm_blank), ["A", "\u{a0}", "B"]);

        let lrm_leading_nl = styled_paragraphs("", "<pre>&#x200E;\nA</pre>");
        assert_eq!(texts(&lrm_leading_nl), ["\u{a0}", "A"]);

        let lrm_between_spaces = styled_paragraphs("", "<pre>A &#x200E; B</pre>");
        assert_eq!(texts(&lrm_between_spaces), ["A \u{a0}B"]);

        let lrm_em_tab = styled_paragraphs("", "<pre><em>&#x200E;</em>\tX</pre>");
        assert_eq!(texts(&lrm_em_tab), ["\u{a0}\u{a0}\u{a0}\u{a0}X"]);

        let preline_lrm_spaces =
            styled_paragraphs("", "<pre style=\"white-space: pre-line\">&#x200E;  A</pre>");
        assert_eq!(texts(&preline_lrm_spaces), ["A"]);

        let preline_lrm_mid = styled_paragraphs(
            "",
            "<pre style=\"white-space: pre-line\">A &#x200E; B</pre>",
        );
        assert_eq!(texts(&preline_lrm_mid), ["A B"]);

        let shy_tab = styled_paragraphs("", "<pre>&shy;\tX</pre>");
        assert_eq!(texts(&shy_tab), ["\u{a0}\u{a0}\u{a0}\u{a0}X"]);

        let shy_blank = styled_paragraphs("", "<pre>A\n&shy;\nB</pre>");
        assert_eq!(texts(&shy_blank), ["A", "\u{a0}", "B"]);

        let mid_shy = styled_paragraphs("", "<pre>su&shy;per</pre>");
        assert_eq!(texts(&mid_shy), ["su\u{00ad}per"]);
    }

    #[test]
    fn preformatted_margins_and_consecutive_br_preserve_indentation_and_blank_lines() {
        let indented_italic = styled_paragraphs(
            "",
            "<p>Before.</p><p style=\"margin-top:2em;white-space:pre\"> <em>Hello</em></p>",
        );
        assert_eq!(texts(&indented_italic), ["Before.", "* * *", "\u{a0}Hello"]);

        let leading_blank = styled_paragraphs(
            "",
            "<p>Before.</p><p style=\"margin-top:2em;white-space:pre\">\nHello</p>",
        );
        assert_eq!(
            texts(&leading_blank),
            ["Before.", "* * *", "\u{a0}", "Hello"]
        );

        let leading_shy = styled_paragraphs(
            "",
            "<p>Before.</p><p style=\"margin-top:2em\"><em>&shy;</em>Hello</p>",
        );
        assert_eq!(texts(&leading_shy), ["Before.", "* * *", "Hello"]);

        let leading_lrm = styled_paragraphs(
            "",
            "<p>Before.</p><p style=\"margin-top:2em\"><em>&#x200E;</em>Hello</p>",
        );
        assert_eq!(texts(&leading_lrm), ["Before.", "* * *", "Hello"]);

        assert_eq!(
            texts(&styled_paragraphs("", "<pre>A<br/><br/>B</pre>")),
            ["A", "\u{a0}", "B"]
        );
        assert_eq!(
            texts(&styled_paragraphs(
                "",
                "<p style=\"white-space:pre-line\">A<br/><br/>B</p>"
            )),
            ["A", "\u{a0}", "B"]
        );
        assert_eq!(texts(&styled_paragraphs("", "<pre>A<br/></pre>")), ["A"]);
        assert_eq!(
            texts(&styled_paragraphs("", "<pre><br/>A</pre>")),
            ["\u{a0}", "A"]
        );
        assert_eq!(
            texts(&styled_paragraphs("", "<pre>A\r<br/>\nB</pre>")),
            ["A", "\u{a0}", "\u{a0}", "B"]
        );
        assert!(styled_paragraphs(
            "",
            "<div style=\"visibility:hidden\"><pre>A<br/><br/>B</pre></div>"
        )
        .is_empty());

        assert_eq!(
            texts(&styled_paragraphs(
                "",
                "<pre> </pre><p style=\"margin-top:2em\">First.</p>"
            )),
            ["First."]
        );
        assert_eq!(
            texts(&styled_paragraphs(
                "",
                "<p>First.</p><p style=\"margin-top:2em;white-space:pre\"> </p>"
            )),
            ["First."]
        );
        assert_eq!(
            texts(&styled_paragraphs(
                "",
                "<pre> <em> </em></pre><p style=\"margin-top:2em\">First.</p>"
            )),
            ["First."]
        );
        assert_eq!(
            texts(&styled_paragraphs(
                "",
                "<p>First.</p><p style=\"margin-top:2em;white-space:pre\"> <em> </em></p>"
            )),
            ["First."]
        );
        assert_eq!(
            texts(&styled_paragraphs(
                "",
                "<p>Before.</p><p style=\"margin-top:2em;white-space:pre\"> \nNext</p>"
            )),
            ["Before.", "* * *", "\u{a0}", "Next"]
        );

        let spaces_200 = " ".repeat(200);
        let overfull_pre = std::format!(
            "<p>Before.</p><p style=\"margin-top:2em;white-space:pre\">{spaces_200}</p><p>After.</p>"
        );
        assert_eq!(
            texts(&styled_paragraphs("", &overfull_pre)),
            ["Before.", "* * *", "After."]
        );
        let trailing_overfull = std::format!(
            "<p>Before.</p><p style=\"margin-top:2em;white-space:pre\">{spaces_200}</p>"
        );
        assert_eq!(
            texts(&styled_paragraphs("", &trailing_overfull)),
            ["Before."]
        );
        let leading_overfull_with_text = std::format!(
            "<p>Before.</p><p style=\"margin-top:2em;white-space:pre\">{spaces_200}X</p>"
        );
        let mut expected_indented = std::string::String::new();
        for _ in 0..200 {
            expected_indented.push('\u{a0}');
        }
        expected_indented.push('X');
        assert_eq!(
            texts(&styled_paragraphs("", &leading_overfull_with_text)),
            ["Before.", "* * *", expected_indented.as_str()]
        );

        let empty_inset_after_top = styled_paragraphs(
            "",
            "<p style=\"margin-top:2em\">A</p><p style=\"margin:2em\"></p><p>B</p>",
        );
        assert_eq!(texts(&empty_inset_after_top), ["A", "* * *", "B"]);
    }

    #[test]
    fn unknown_length_suffixes_do_not_replace_valid_margins_or_indents() {
        let found = styled_paragraphs(
            ".bad-margin { margin-top: 2em; margin-top: 2bogus } \
             .bad-shorthand { margin: 2em 0 0; margin: 1em 2bogus } \
             .bad-indent { text-indent: 0; text-indent: 2bogus } \
             .valid-cm { margin-top: 1cm }",
            "<p>A</p>\
             <p class=\"bad-margin\">B</p>\
             <p>C</p>\
             <p class=\"bad-shorthand\">D</p>\
             <p>E</p>\
             <p class=\"bad-indent\">F</p>\
             <p class=\"valid-cm\">G</p>",
        );
        assert_eq!(
            texts(&found),
            ["A", "* * *", "B", "C", "* * *", "D", "E", "F", "G"]
        );
        let f_para = found.iter().find(|p| p.text == "F").unwrap();
        assert!(f_para.unindented);
    }

    #[test]
    fn headings_honor_white_space_declarations_while_keeping_role_bold_center() {
        #[derive(Default)]
        struct HeadingSink {
            items: StdVec<(std::string::String, TextRole, FontStyle, TextAlign)>,
        }
        impl XhtmlBlockSink for HeadingSink {
            fn push_block(
                &mut self,
                text: &str,
                role: TextRole,
                style: FontStyle,
                align: TextAlign,
                _: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                if !text.is_empty() {
                    self.items
                        .push((std::string::String::from(text), role, style, align));
                }
                Ok(())
            }
        }
        let mut book = StyledBook::new(&[("s.css", "h1, p { white-space: pre-line }")]);
        let (streamed, whole) = book.parse::<HeadingSink>(
            "<html><head><link rel=\"stylesheet\" href=\"s.css\"/></head>\
             <body><h1>Line  one\nLine two</h1><h2>Single  line\ncollapsed</h2></body></html>",
        );
        assert_eq!(streamed.items, whole.items);
        assert_eq!(
            streamed.items,
            [
                (
                    std::string::String::from("Line one"),
                    TextRole::Heading1,
                    FontStyle::Bold,
                    TextAlign::Center
                ),
                (
                    std::string::String::from("Line two"),
                    TextRole::Heading1,
                    FontStyle::Bold,
                    TextAlign::Center
                ),
                (
                    std::string::String::from("Single line collapsed"),
                    TextRole::Heading2,
                    FontStyle::Bold,
                    TextAlign::Center
                ),
            ]
        );
    }

    #[test]
    fn disabled_and_non_css_stylesheets_are_skipped_and_head_entities_are_decoded() {
        let mut book = StyledBook::new(&[
            ("OEBPS/disabled.css", ".keep { display: none }"),
            ("OEBPS/xsl.css", ".keep2 { display: none }"),
            ("OEBPS/empty-mime.css", ".keep6 { display: none }"),
            ("OEBPS/base.css", ".overridden { display: none }"),
            ("OEBPS/override.css", ".overridden { display: block }"),
            ("OEBPS/a&b.css", ".amp { display: none }"),
            ("OEBPS/a&amp;b.css", ".amp { font-weight: bold }"),
        ]);
        let (streamed, whole) = book.parse_at::<ParagraphSink>(
            "OEBPS/ch1.xhtml",
            concat!(
                "<html><head>",
                r#"<link rel="stylesheet" disabled="disabled" href="disabled.css"/>"#,
                r#"<link rel="stylesheet" type="text/xsl" href="xsl.css"/>"#,
                r#"<link rel="stylesheet" type="; charset=utf-8" href="empty-mime.css"/>"#,
                r#"<link rel="stylesheet" href="base.css"/>"#,
                r#"<link rel="style&#115;heet" type="text&#47;css; charset=utf-8" media="only&#32;screen" href="over&#114;ide&#46;css"/>"#,
                r#"<link rel="stylesheet" href="a&amp;amp;b.css"/>"#,
                r#"<style disabled>.keep3 { display: none }</style>"#,
                r#"<style type="text/plain">.keep4 { display: none }</style>"#,
                r#"<style media="print &#47;* screen *&#47;">.keep5 { display: none }</style>"#,
                r#"<style type="; charset=utf-8">.keep7 { display: none }</style>"#,
                r#"<style media="(unknown: a\), screen)">.keep8 { display: none }</style>"#,
                r#"<style type="text&#47;css" media="screen">.drop { display: none }</style>"#,
                "</head><body>",
                r#"<p class="keep">Keep1</p>"#,
                r#"<p class="keep2">Keep2</p>"#,
                r#"<p class="keep3">Keep3</p>"#,
                r#"<p class="keep4">Keep4</p>"#,
                r#"<p class="keep5">Keep5</p>"#,
                r#"<p class="keep6">Keep6</p>"#,
                r#"<p class="keep7">Keep7</p>"#,
                r#"<p class="keep8">Keep8</p>"#,
                r#"<p class="overridden">Shown</p>"#,
                r#"<p class="amp">AmpShown</p>"#,
                r#"<p class="drop">Dropped</p>"#,
                "</body></html>",
            ),
        );
        assert_eq!(streamed.done, whole.done);
        let found = streamed.done;
        assert_eq!(
            texts(&found),
            [
                "Keep1", "Keep2", "Keep3", "Keep4", "Keep5", "Keep6", "Keep7", "Keep8", "Shown",
                "AmpShown",
            ]
        );
        let amp = found.iter().find(|p| p.text == "AmpShown").unwrap();
        assert_eq!(amp.style, FontStyle::Bold);
    }

    #[test]
    fn decorative_star_separator_prevents_duplicate_margin_scene_break() {
        let css = ".top { margin-top: 2em } .bottom { margin-bottom: 2em } .both { margin: 2em 0 }";
        let found = styled_paragraphs(
            css,
            "<p>A</p><p>***</p><p class=\"top\">B</p>\
             <p class=\"bottom\">C</p><p>* * *</p><p>D</p>\
             <p>E</p><p class=\"both\">*&#160;*&#160;*</p><p>F</p>\
             <p>G</p><p>**</p><p class=\"top\">H</p>\
             <p>I</p><pre>***</pre><p class=\"top\">J</p>\
             <p>K</p><p class=\"top\">***&lrm;</p><p>L</p>\
             <p>M</p><p class=\"top\">***&lrm; text</p>",
        );
        assert_eq!(
            texts(&found),
            [
                "A",
                "***",
                "B",
                "C",
                "* * *",
                "D",
                "E",
                "*\u{a0}*\u{a0}*",
                "F",
                "G",
                "**",
                "* * *",
                "H",
                "I",
                "***",
                "* * *",
                "J",
                "K",
                "***\u{200e}",
                "L",
                "M",
                "* * *",
                "***\u{200e} text",
            ]
        );
    }

    #[test]
    fn styled_decorative_star_separator_keeps_single_break_with_following_margin() {
        let css = ".top { margin-top: 2em } .bottom { margin-bottom: 2em } .both { margin: 2em 0 }";
        for (sep, expected_sep) in [
            ("<p><em>***</em></p>", "***"),
            ("<p><em>*</em> <strong>*</strong> *</p>", "* * *"),
            (
                "<p><em>*</em>&#160;<strong>*</strong>&#160;*</p>",
                "*\u{a0}*\u{a0}*",
            ),
        ] {
            let body = std::format!("<p>Before</p>{sep}<p class=\"top\">After</p>");
            let found = styled_paragraphs(css, &body);
            assert_eq!(
                texts(&found),
                ["Before", expected_sep, "After"],
                "unexpected margin break after styled separator {sep}"
            );

            let both_adj =
                std::format!("<p class=\"bottom\">Before</p>{sep}<p class=\"top\">After</p>");
            let found_both_adj = styled_paragraphs(css, &both_adj);
            assert_eq!(
                texts(&found_both_adj),
                ["Before", expected_sep, "After"],
                "unexpected margin break around styled separator {sep}"
            );
        }

        let both_on_sep = styled_paragraphs(
            css,
            "<p>Before</p><p class=\"both\"><em>***</em></p><p>After</p>",
        );
        assert_eq!(texts(&both_on_sep), ["Before", "***", "After"]);

        let two_stars = styled_paragraphs(
            css,
            "<p class=\"bottom\">Before</p><p><em>**</em></p><p class=\"top\">After</p>",
        );
        assert_eq!(
            texts(&two_stars),
            ["Before", "* * *", "**", "* * *", "After"]
        );

        let with_text = styled_paragraphs(
            css,
            "<p>Before</p><p><em>***</em> text</p><p class=\"top\">After</p>",
        );
        assert_eq!(texts(&with_text), ["Before", "*** text", "* * *", "After"]);
    }

    #[test]
    fn invisible_only_paragraphs_do_not_produce_phantom_scene_breaks() {
        let css = ".gap { margin-top: 2em }";
        for (opener, expected) in [
            ("<p>&#x200E;</p>", &["\u{200e}", "First."][..]),
            ("<p>&#x200B;</p>", &["\u{200b}", "First."][..]),
            ("<p>&shy;</p>", &["\u{00ad}", "First."][..]),
            ("<p>&#x3000;</p>", &["\u{3000}", "First."][..]),
            ("<p><em>&#x200E;</em></p>", &["First."][..]),
        ] {
            let leading = std::format!("{opener}<p class=\"gap\">First.</p>");
            let found = styled_paragraphs(css, &leading);
            assert_eq!(texts(&found), expected, "{opener}");
        }

        let trailing = styled_paragraphs(css, "<p>First.</p><p class=\"gap\">&#x200E;</p>");
        assert_eq!(texts(&trailing), ["First.", "\u{200e}"]);

        let collapsed = styled_paragraphs(
            css,
            "<p>First.</p><p class=\"gap\">&#x200E;</p><p>Second.</p>",
        );
        assert_eq!(
            texts(&collapsed),
            ["First.", "\u{200e}", "* * *", "Second."]
        );

        let lrm_star_sep = styled_paragraphs(
            css,
            "<p>Before.</p><p class=\"gap\">&#x200E;***</p><p class=\"gap\">After.</p>",
        );
        assert_eq!(texts(&lrm_star_sep), ["Before.", "\u{200e}***", "After."]);
    }

    #[test]
    fn styled_star_prefix_preserves_styles_margins_and_inline_images() {
        #[derive(Default)]
        struct StyleImageSink {
            events: StdVec<(std::string::String, FontStyle, bool)>,
        }
        impl XhtmlBlockSink for StyleImageSink {
            fn push_block(
                &mut self,
                text: &str,
                _: TextRole,
                style: FontStyle,
                _: TextAlign,
                paragraph_end: bool,
                _: u32,
            ) -> Result<(), XhtmlError> {
                self.events
                    .push((std::string::String::from(text), style, paragraph_end));
                Ok(())
            }
            fn push_image_with_break(
                &mut self,
                src: &str,
                _: Option<&str>,
                _: bool,
                offset: u32,
                scene_break_before: bool,
                _context: Option<ImageContext>,
            ) -> Result<(u32, bool), XhtmlError> {
                if scene_break_before {
                    self.push_block(
                        "* * *",
                        TextRole::Body,
                        FontStyle::Regular,
                        TextAlign::Center,
                        true,
                        offset,
                    )?;
                }
                self.events
                    .push((std::format!("[img:{src}]"), FontStyle::Regular, false));
                Ok((
                    crate::anchor::block_stream_len("* * *".len()) * u32::from(scene_break_before)
                        + 1,
                    true,
                ))
            }
            fn wants_inline_images(&self) -> bool {
                true
            }
        }

        let mut buf = [0u8; 1024];
        let mut rules = CssRules::new(&mut buf);

        let xhtml = concat!(
            "<html><head><style>.bottom { margin-bottom: 2em }</style></head>",
            "<body>",
            "<p class=\"bottom\">Before</p>",
            "<p><em>*</em> text</p>",
            "<p class=\"bottom\">Between</p>",
            "<p><em>*</em> *text</p>",
            "<p class=\"bottom\">BeforeImg</p>",
            "<p><em>*</em><img src=\"x.png\"/></p>",
            "</body></html>",
        );
        let mut whole = StyleImageSink::default();
        rules.begin_chapter(true);
        xhtml_blocks_to_sink(xhtml, Some(&mut rules), &mut whole).expect("whole parses");

        let mut streamed = StyleImageSink::default();
        let mut tok = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        rules.begin_chapter(true);
        for chunk in xhtml.as_bytes().chunks(5) {
            tok.feed_xhtml_blocks(chunk, &mut parser, Some(&mut rules), &mut streamed)
                .expect("stream parses");
        }
        tok.finish_xhtml_blocks(&mut parser, &mut streamed)
            .expect("finishes");
        assert_eq!(whole.events, streamed.events);
        assert_eq!(
            whole.events,
            [
                ("".into(), FontStyle::Regular, true),
                ("Before".into(), FontStyle::Regular, true),
                ("".into(), FontStyle::Regular, true),
                ("* * *".into(), FontStyle::Regular, true),
                ("*".into(), FontStyle::Italic, false),
                (" text".into(), FontStyle::Regular, true),
                ("".into(), FontStyle::Regular, true),
                ("Between".into(), FontStyle::Regular, true),
                ("".into(), FontStyle::Regular, true),
                ("* * *".into(), FontStyle::Regular, true),
                ("*".into(), FontStyle::Italic, false),
                (" *".into(), FontStyle::Regular, false),
                ("text".into(), FontStyle::Regular, true),
                ("".into(), FontStyle::Regular, true),
                ("BeforeImg".into(), FontStyle::Regular, true),
                ("".into(), FontStyle::Regular, true),
                ("* * *".into(), FontStyle::Regular, true),
                ("*".into(), FontStyle::Italic, false),
                ("[img:x.png]".into(), FontStyle::Regular, false),
                ("".into(), FontStyle::Regular, true),
                ("".into(), FontStyle::Regular, true),
                ("".into(), FontStyle::Regular, true),
            ]
        );
    }

    #[test]
    fn xhtml_blocks_number_ordered_list_items() {
        let xhtml = "<body><ol><li>One</li><li>Two</li></ol></body>";
        let mut blocks = heapless::Vec::<TextBlock<64>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text, "1. One");
        assert_eq!(blocks[1].text, "2. Two");
    }

    #[test]
    fn xhtml_blocks_mark_center_aligned_blocks() {
        let xhtml =
            r#"<body><p class="center">Title</p><p style="text-align: center">Author</p></body>"#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text, "Title");
        assert_eq!(blocks[0].align, TextAlign::Center);
        assert_eq!(blocks[1].text, "Author");
        assert_eq!(blocks[1].align, TextAlign::Center);
    }

    #[test]
    fn xhtml_empty_elements_do_not_style_the_following_text() {
        let xhtml = r#"<body><p>Before<em/>after<strong />still normal</p><table align="center"/><p>Ordinary paragraph</p></body>"#;
        let mut whole = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(xhtml, None, &mut whole).expect("whole document parses");
        assert!(!whole.fragments.is_empty());
        for (text, role, style, align, _) in &whole.fragments {
            assert_eq!(*role, TextRole::Body, "{text}");
            assert_eq!(*style, FontStyle::Regular, "{text}");
            assert_eq!(*align, TextAlign::Justify, "{text}");
        }
        assert_eq!(
            whole
                .fragments
                .iter()
                .map(|fragment| fragment.0.as_str())
                .collect::<std::string::String>(),
            "Beforeafterstill normalOrdinary paragraph"
        );
        for chunk_len in [1, 3, 16, 4096] {
            let mut streamed = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk parses");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("stream finishes");
            assert_eq!(
                streamed.fragments, whole.fragments,
                "chunk size {chunk_len}"
            );
        }
    }

    #[test]
    fn xhtml_empty_elements_preserve_enclosing_styles_and_body_boundaries() {
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink("<body/><p>Outside the body</p>", None, &mut sink).unwrap();
        assert!(sink.fragments.is_empty());
        xhtml_blocks_to_sink(
            "<body><p><strong>Bold<em/>still bold</strong>regular</p></body>",
            None,
            &mut sink,
        )
        .unwrap();
        assert_eq!(sink.fragments.len(), 3);
        assert_eq!(sink.fragments[0].2, FontStyle::Bold);
        assert_eq!(sink.fragments[1].2, FontStyle::Bold);
        assert_eq!(sink.fragments[2].2, FontStyle::Regular);
    }

    #[test]
    fn xhtml_empty_blockquotes_preserve_enclosing_role_and_alignment() {
        let xhtml = "<body><blockquote>Before<blockquote/>After</blockquote></body>";
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(xhtml, None, &mut sink).unwrap();
        assert_eq!(sink.fragments.len(), 2);
        assert_eq!(sink.fragments[0].0, "Before");
        assert_eq!(sink.fragments[0].1, TextRole::BlockQuote);
        assert_eq!(sink.fragments[0].2, FontStyle::Italic);
        assert_eq!(sink.fragments[0].3, TextAlign::Left);
        assert_eq!(sink.fragments[1].0, "After");
        assert_eq!(sink.fragments[1].1, TextRole::BlockQuote);
        assert_eq!(sink.fragments[1].2, FontStyle::Italic);
        assert_eq!(sink.fragments[1].3, TextAlign::Left);

        for chunk_len in [1, 3, 16, 4096] {
            let mut streamed = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk parses");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("stream finishes");
            assert_eq!(streamed.fragments, sink.fragments, "chunk size {chunk_len}");
        }
    }

    #[test]
    fn xhtml_empty_elements_at_stack_limits_do_not_pop_enclosing_containers() {
        // Table capacity is 4. An empty table at capacity must not pop the 4th table.
        let xhtml_table = r#"<body>
            <table align="left"><tr><td>
            <table align="center"><tr><td>
            <table align="left"><tr><td>
            <table align="center"><tr><td>
                <table align="right"/>
                <p>Cell in table 4</p>
            </td></tr></table>
            </td></tr></table>
            </td></tr></table>
            </td></tr></table>
        </body>"#;
        let mut sink_table = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(xhtml_table, None, &mut sink_table).unwrap();
        let cell = sink_table
            .fragments
            .iter()
            .find(|fragment| fragment.0 == "Cell in table 4")
            .expect("cell found");
        assert_eq!(cell.3, TextAlign::Center);

        for chunk_len in [1, 3, 16, 4096] {
            let mut streamed = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml_table.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk parses");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("stream finishes");
            assert_eq!(
                streamed.fragments, sink_table.fragments,
                "chunk size {chunk_len}"
            );
        }

        // List capacity is 8. An empty list at capacity must not pop the 8th list.
        let xhtml_list = r#"<body>
            <ol><li>Level 1
            <ol><li>Level 2
            <ol><li>Level 3
            <ol><li>Level 4
            <ol><li>Level 5
            <ol><li>Level 6
            <ol><li>Level 7
            <ol><li>First item at level 8</li><ul/><li>Second item at level 8</li></ol>
            </li></ol>
            </li></ol>
            </li></ol>
            </li></ol>
            </li></ol>
            </li></ol>
            </li></ol>
        </body>"#;
        let mut sink_list = RecordingSink {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(xhtml_list, None, &mut sink_list).unwrap();
        let texts: StdVec<&str> = sink_list
            .fragments
            .iter()
            .map(|fragment| fragment.0.as_str())
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("2. Second item at level 8")),
            "texts: {texts:?}"
        );

        for chunk_len in [1, 3, 16, 4096] {
            let mut streamed = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml_list.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk parses");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("stream finishes");
            assert_eq!(
                streamed.fragments, sink_list.fragments,
                "chunk size {chunk_len}"
            );
        }
    }

    #[test]
    fn xhtml_empty_elements_at_saturation_depth_do_not_decrement_styles() {
        let mut parser = XhtmlBlockStreamParser::new(true);
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        // Saturate bold and italic depths to 255.
        for _ in 0..255 {
            parser.handle_start("strong", None, &mut sink).unwrap();
            parser.handle_start("em", None, &mut sink).unwrap();
        }
        // Self-closing elements at saturation limit must not prematurely decrement when closed.
        parser.handle_start("strong/", None, &mut sink).unwrap();
        parser.handle_start("em/", None, &mut sink).unwrap();
        // Unwind 254 enclosing levels: exactly one enclosing level remains open.
        for _ in 0..254 {
            parser.handle_end("strong", &mut sink).unwrap();
            parser.handle_end("em", &mut sink).unwrap();
        }
        parser
            .handle_text("still bold and italic", &mut sink)
            .unwrap();
        parser.finish(&mut sink).unwrap();
        assert_eq!(sink.fragments.len(), 1);
        assert_eq!(sink.fragments[0].2, FontStyle::BoldItalic);
    }

    #[test]
    fn xhtml_blocks_emit_simple_table_rows() {
        let xhtml = r#"
            <body>
              <h1>CONTENTS</h1>
              <table style="margin-left: auto; margin-right: auto;">
                <tr><td>I</td><td>Introduction</td></tr>
                <tr><td>II</td><td>The Machine</td></tr>
              </table>
            </body>
        "#;
        let mut blocks = heapless::Vec::<TextBlock<64>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks[0].text, "CONTENTS");
        assert_eq!(blocks[0].align, TextAlign::Center);
        assert_eq!(blocks[1].text, "I Introduction");
        assert_eq!(blocks[1].align, TextAlign::Center);
        assert_eq!(blocks[2].text, "II The Machine");
        assert_eq!(blocks[2].align, TextAlign::Center);
        assert_eq!(blocks.len(), 3);
    }

    #[test]
    fn epub3_nav_emits_flat_toc_records() {
        struct Sink {
            items: Vec<(heapless::String<32>, heapless::String<48>, u8), 8>,
        }
        impl EpubTocSink for Sink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut stored_title = heapless::String::<32>::new();
                let mut stored_href = heapless::String::<48>::new();
                stored_title
                    .push_str(title)
                    .map_err(|_| TocError::TooManyItems)?;
                stored_href
                    .push_str(href)
                    .map_err(|_| TocError::TooManyItems)?;
                self.items
                    .push((stored_title, stored_href, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc"><ol>
                <li><a href="chapter1.xhtml#start">Introduction</a></li>
                <li><a href="chapter2.xhtml">The Machine</a>
                  <ol><li><a href="chapter2.xhtml#part">A room</a></li></ol>
                </li>
              </ol></nav>
            </body></html>
        "#;
        let mut sink = Sink { items: Vec::new() };
        parse_epub3_nav_to_sink(nav, &mut sink).expect("nav parses");

        assert_eq!(sink.items.len(), 3);
        assert_eq!(sink.items[0].0.as_str(), "Introduction");
        assert_eq!(sink.items[0].1.as_str(), "chapter1.xhtml#start");
        assert_eq!(sink.items[0].2, 1);
        assert_eq!(sink.items[2].0.as_str(), "A room");
        assert_eq!(sink.items[2].2, 2);
    }

    #[test]
    fn epub2_ncx_emits_flat_toc_records() {
        struct Sink {
            items: Vec<(heapless::String<32>, heapless::String<48>, u8), 8>,
        }
        impl EpubTocSink for Sink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut stored_title = heapless::String::<32>::new();
                let mut stored_href = heapless::String::<48>::new();
                stored_title
                    .push_str(title)
                    .map_err(|_| TocError::TooManyItems)?;
                stored_href
                    .push_str(href)
                    .map_err(|_| TocError::TooManyItems)?;
                self.items
                    .push((stored_title, stored_href, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let ncx = r#"
            <ncx><navMap>
              <navPoint><navLabel><text>Introduction</text></navLabel><content src="chapter1.xhtml"/>
                <navPoint><navLabel><text>Part A</text></navLabel><content src="chapter1.xhtml#a"/></navPoint>
              </navPoint>
              <navPoint><navLabel><text>The Machine</text></navLabel><content src="chapter2.xhtml"/></navPoint>
            </navMap></ncx>
        "#;
        let mut sink = Sink { items: Vec::new() };
        parse_epub2_ncx_to_sink(ncx, &mut sink).expect("ncx parses");

        assert_eq!(sink.items.len(), 3);
        assert_eq!(sink.items[0].0.as_str(), "Introduction");
        assert_eq!(sink.items[0].1.as_str(), "chapter1.xhtml");
        assert_eq!(sink.items[0].2, 1);
        assert_eq!(sink.items[1].0.as_str(), "Part A");
        assert_eq!(sink.items[1].2, 2);
        assert_eq!(sink.items[2].0.as_str(), "The Machine");
    }

    #[test]
    fn ncx_stream_keeps_multibyte_titles_across_any_chunking() {
        struct CountingSink(Vec<(heapless::String<64>, heapless::String<64>, u8), 16>);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let mut h = heapless::String::<64>::new();
                let _ = t.push_str(title);
                let _ = h.push_str(href);
                self.0
                    .push((t, h, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let ncx = "<ncx><navMap>\
            <navPoint><navLabel><text>Pr\u{e9}face \u{2014} \u{4e16}\u{754c}</text></navLabel>\
            <content src=\"ch1.xhtml\"/></navPoint>\
            <navPoint><navLabel><text>Caf\u{e9} &amp; r\u{ea}ve</text></navLabel>\
            <content src=\"ch2.xhtml\"/></navPoint>\
            </navMap></ncx>";

        let mut slice_sink = CountingSink(Vec::new());
        parse_epub2_ncx_to_sink(ncx, &mut slice_sink).expect("slice parses");
        assert_eq!(slice_sink.0.len(), 2);

        // One byte at a time: every UTF-8 sequence and the entity get
        // split across feed calls, which the old char-per-byte text
        // accumulation turned into mojibake.
        let mut tokenizer = StreamingXmlTokenizer::new();
        let mut parser = NcxStreamParser::new();
        let mut stream_sink = CountingSink(Vec::new());
        for byte in ncx.as_bytes() {
            tokenizer
                .feed_ncx(core::slice::from_ref(byte), &mut parser, &mut stream_sink)
                .expect("byte feeds");
        }
        tokenizer
            .finish_ncx(&mut parser, &mut stream_sink)
            .expect("finish");

        assert_eq!(slice_sink.0.len(), stream_sink.0.len());
        for (a, b) in slice_sink.0.iter().zip(stream_sink.0.iter()) {
            assert_eq!(a.0.as_str(), b.0.as_str());
            assert_eq!(a.1.as_str(), b.1.as_str());
        }
    }

    #[test]
    fn epub2_ncx_stream_matches_slice_parser() {
        struct CountingSink(Vec<(heapless::String<64>, heapless::String<64>, u8), 256>);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let mut h = heapless::String::<64>::new();
                let _ = t.push_str(title);
                let _ = h.push_str(href);
                self.0
                    .push((t, h, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let ncx = r#"<?xml version='1.0' encoding='utf-8'?>
            <ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
              <head><meta name="dtb:uid" content="x"/></head>
              <navMap>
                <navPoint><navLabel><text>Introduction</text></navLabel><content src="chapter1.xhtml"/>
                  <navPoint><navLabel><text>Part A</text></navLabel><content src="chapter1.xhtml#a"/></navPoint>
                </navPoint>
                <navPoint><navLabel><text>The Machine</text></navLabel><content src="chapter2.xhtml"/></navPoint>
              </navMap>
            </ncx>"#;

        let mut slice_sink = CountingSink(Vec::new());
        parse_epub2_ncx_to_sink(ncx, &mut slice_sink).expect("slice parses");

        let mut stream = SliceByteStream::new(ncx.as_bytes());
        let mut stream_sink = CountingSink(Vec::new());
        parse_epub2_ncx_stream(&mut stream, &mut stream_sink).expect("stream parses");

        assert_eq!(slice_sink.0.len(), stream_sink.0.len());
        for (a, b) in slice_sink.0.iter().zip(stream_sink.0.iter()) {
            assert_eq!(a.0.as_str(), b.0.as_str());
            assert_eq!(a.1.as_str(), b.1.as_str());
            assert_eq!(a.2, b.2);
        }
    }

    #[test]
    fn epub3_nav_stream_matches_slice_parser() {
        struct CountingSink(Vec<(heapless::String<64>, heapless::String<64>, u8), 16>);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let mut h = heapless::String::<64>::new();
                let _ = t.push_str(title);
                let _ = h.push_str(href);
                self.0
                    .push((t, h, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc"><ol>
                <!-- the reader's contents -->
                <?foo it's okay?>
                <li><a title="1 > 0, href='wrong.xhtml'" href="chapter1.xhtml#start">Introduction</a></li>
                <li><a href="chapter2.xhtml">The Machine</a>
                  <ol><li><a href="chapter2.xhtml#part">A room</a></li></ol>
                </li>
              </ol></nav>
            </body></html>
        "#;

        let mut slice_sink = CountingSink(Vec::new());
        parse_epub3_nav_to_sink(nav, &mut slice_sink).expect("slice parses");

        let mut stream = SliceByteStream::new(nav.as_bytes());
        let mut stream_sink = CountingSink(Vec::new());
        parse_epub3_nav_stream(&mut stream, &mut stream_sink).expect("stream parses");

        assert_eq!(slice_sink.0.len(), 3);
        assert_eq!(slice_sink.0[0].1.as_str(), "chapter1.xhtml#start");
        assert_eq!(slice_sink.0.len(), stream_sink.0.len());
        for (a, b) in slice_sink.0.iter().zip(stream_sink.0.iter()) {
            assert_eq!(a.0.as_str(), b.0.as_str());
            assert_eq!(a.1.as_str(), b.1.as_str());
            assert_eq!(a.2, b.2);
        }
    }

    #[test]
    fn epub2_ncx_cdata_preserves_literal_entity_syntax() {
        struct CountingSink(Vec<(heapless::String<64>, heapless::String<64>, u8), 16>);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let mut h = heapless::String::<64>::new();
                let _ = t.push_str(title);
                let _ = h.push_str(href);
                self.0
                    .push((t, h, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let ncx = r#"<?xml version='1.0' encoding='utf-8'?>
            <ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
              <navMap>
                <navPoint>
                  <navLabel><text><![CDATA[Chapter &lt; 10]]></text></navLabel>
                  <content src="chapter1.xhtml"/>
                </navPoint>
                <navPoint>
                  <navLabel><text>Chapter &lt; 11</text></navLabel>
                  <content src="chapter2.xhtml"/>
                </navPoint>
              </navMap>
            </ncx>"#;

        let mut slice_sink = CountingSink(Vec::new());
        parse_epub2_ncx_to_sink(ncx, &mut slice_sink).expect("slice parses");
        assert_eq!(slice_sink.0.len(), 2);
        assert_eq!(slice_sink.0[0].0.as_str(), "Chapter &lt; 10");
        assert_eq!(slice_sink.0[1].0.as_str(), "Chapter < 11");

        let mut stream = SliceByteStream::new(ncx.as_bytes());
        let mut stream_sink = CountingSink(Vec::new());
        parse_epub2_ncx_stream(&mut stream, &mut stream_sink).expect("stream parses");
        assert_eq!(stream_sink.0.len(), 2);
        assert_eq!(stream_sink.0[0].0.as_str(), "Chapter &lt; 10");
        assert_eq!(stream_sink.0[1].0.as_str(), "Chapter < 11");
    }

    #[test]
    fn epub3_nav_cdata_preserves_literal_entity_syntax() {
        struct CountingSink(Vec<(heapless::String<64>, heapless::String<64>, u8), 16>);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let mut h = heapless::String::<64>::new();
                let _ = t.push_str(title);
                let _ = h.push_str(href);
                self.0
                    .push((t, h, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc"><ol>
                <li><a href="chapter1.xhtml"><![CDATA[Chapter &lt; 10]]></a></li>
                <li><a href="chapter2.xhtml">Chapter &lt; 11</a></li>
              </ol></nav>
            </body></html>
        "#;

        let mut slice_sink = CountingSink(Vec::new());
        parse_epub3_nav_to_sink(nav, &mut slice_sink).expect("slice parses");
        assert_eq!(slice_sink.0.len(), 2);
        assert_eq!(slice_sink.0[0].0.as_str(), "Chapter &lt; 10");
        assert_eq!(slice_sink.0[1].0.as_str(), "Chapter < 11");

        let mut stream = SliceByteStream::new(nav.as_bytes());
        let mut stream_sink = CountingSink(Vec::new());
        parse_epub3_nav_stream(&mut stream, &mut stream_sink).expect("stream parses");
        assert_eq!(stream_sink.0.len(), 2);
        assert_eq!(stream_sink.0[0].0.as_str(), "Chapter &lt; 10");
        assert_eq!(stream_sink.0[1].0.as_str(), "Chapter < 11");
    }

    #[test]
    fn epub3_nav_skips_page_list_and_landmarks() {
        // A real EPUB 3 nav document carries the `toc` alongside a `page-list`
        // (roman-numeral / numeric page markers) and `landmarks` navs. Only the
        // toc lists chapters; the others must not leak in as phantom chapters.
        struct CountingSink(Vec<(heapless::String<64>, heapless::String<64>, u8), 16>);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let mut h = heapless::String::<64>::new();
                let _ = t.push_str(title);
                let _ = h.push_str(href);
                self.0
                    .push((t, h, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc"><ol>
                <li><a href="chapter1.xhtml">Introduction</a></li>
                <li><a href="chapter2.xhtml">The Machine</a></li>
              </ol></nav>
              <nav epub:type="page-list" role="doc-pagelist"><ol>
                <li><a href="front.xhtml#pi">i</a></li>
                <li><a href="front.xhtml#pii">ii</a></li>
                <li><a href="front.xhtml#piii">iii</a></li>
                <li><a href="chapter1.xhtml#p1">1</a></li>
                <li><a href="chapter1.xhtml#p2">2</a></li>
              </ol></nav>
              <nav epub:type="landmarks"><ol>
                <li><a epub:type="cover" href="cover.xhtml">Cover</a></li>
                <li><a epub:type="bodymatter" href="chapter1.xhtml">Start Reading</a></li>
              </ol></nav>
              <nav role="doc-pagelist"><ol>
                <li><a href="back.xhtml#pix">ix</a></li>
                <li><a href="back.xhtml#px">x</a></li>
              </ol></nav>
              <nav aria-label="Index"><ol>
                <li><a href="back.xhtml#index-a">A</a></li>
                <li><a href="back.xhtml#index-b">B</a></li>
              </ol></nav>
              <nav id="loi"><ol>
                <li><a href="figures.xhtml#f1">Figure 1</a></li>
              </ol></nav>
              <nav class="page_list"><ol>
                <li><a href="back.xhtml#pxi">xi</a></li>
              </ol></nav>
              <nav epub:type="lot"><ol>
                <li><a href="tables.xhtml#t1">Table 1</a></li>
              </ol></nav>
            </body></html>
        "#;

        let expected = [
            ("Introduction", "chapter1.xhtml"),
            ("The Machine", "chapter2.xhtml"),
        ];

        let mut slice_sink = CountingSink(Vec::new());
        parse_epub3_nav_to_sink(nav, &mut slice_sink).expect("slice parses");
        assert_eq!(slice_sink.0.len(), expected.len());
        for (item, (title, href)) in slice_sink.0.iter().zip(expected.iter()) {
            assert_eq!(item.0.as_str(), *title);
            assert_eq!(item.1.as_str(), *href);
        }

        // The streaming parser (the one that runs on-device) must agree.
        let mut stream = SliceByteStream::new(nav.as_bytes());
        let mut stream_sink = CountingSink(Vec::new());
        parse_epub3_nav_stream(&mut stream, &mut stream_sink).expect("stream parses");
        assert_eq!(stream_sink.0.len(), expected.len());
        for (item, (title, href)) in stream_sink.0.iter().zip(expected.iter()) {
            assert_eq!(item.0.as_str(), *title);
            assert_eq!(item.1.as_str(), *href);
        }
    }

    #[test]
    fn epub3_nav_unlinked_parent_span_does_not_nest_subsequent_chapters_under_prior_link() {
        struct LevelSink(Vec<(heapless::String<64>, u8), 16>);
        impl EpubTocSink for LevelSink {
            fn push_toc(&mut self, title: &str, _href: &str, level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let _ = t.push_str(title);
                self.0.push((t, level)).map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc"><ol>
                <li><a href="cover.xhtml">Cover</a></li>
                <li><a href="map.xhtml">Map</a></li>
                <li><span>Act One: Wandering</span>
                  <ol>
                    <li><a href="chapter1.xhtml">Chapter 1</a></li>
                    <li><a href="chapter2.xhtml">Chapter 2</a></li>
                  </ol>
                </li>
                <li><a href="afterword.xhtml">Afterword</a></li>
              </ol></nav>
            </body></html>
        "#;

        let expected = [
            ("Cover", 1),
            ("Map", 1),
            ("Chapter 1", 1),
            ("Chapter 2", 1),
            ("Afterword", 1),
        ];

        let mut slice_sink = LevelSink(Vec::new());
        parse_epub3_nav_to_sink(nav, &mut slice_sink).expect("slice parses");
        assert_eq!(slice_sink.0.len(), expected.len());
        for (item, (title, level)) in slice_sink.0.iter().zip(expected.iter()) {
            assert_eq!(item.0.as_str(), *title);
            assert_eq!(item.1, *level);
        }

        let mut stream = SliceByteStream::new(nav.as_bytes());
        let mut stream_sink = LevelSink(Vec::new());
        parse_epub3_nav_stream(&mut stream, &mut stream_sink).expect("stream parses");
        assert_eq!(stream_sink.0.len(), expected.len());
        for (item, (title, level)) in stream_sink.0.iter().zip(expected.iter()) {
            assert_eq!(item.0.as_str(), *title);
            assert_eq!(item.1, *level);
        }
    }

    #[test]
    fn epub3_nav_invalid_parent_anchors_do_not_steal_nested_chapters() {
        struct LevelSink(Vec<(heapless::String<64>, u8), 16>);
        impl EpubTocSink for LevelSink {
            fn push_toc(&mut self, title: &str, _href: &str, level: u8) -> Result<(), TocError> {
                let mut label = heapless::String::<64>::new();
                let _ = label.push_str(title);
                self.0
                    .push((label, level))
                    .map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"<html><body><nav epub:type="toc"><ol>
            <li><a href="intro.xhtml">Introduction</a></li>
            <li><a href="">Empty href</a><ol>
                <li><a href="c1.xhtml">Chapter 1</a></li>
            </ol></li>
            <li><a>Missing href</a><ol>
                <li><a href="c2.xhtml">Chapter 2</a></li>
            </ol></li>
            <li><a href="blank.xhtml"> </a><ol>
                <li><a href="c3.xhtml">Chapter 3</a></li>
            </ol></li>
            <li><a href="part.xhtml">Valid Part</a><ol>
                <li><a href="c4.xhtml">Chapter 4</a></li>
            </ol></li>
        </ol></nav></body></html>"#;
        let expected = [
            ("Introduction", 1),
            ("Chapter 1", 1),
            ("Chapter 2", 1),
            ("Chapter 3", 1),
            ("Valid Part", 1),
            ("Chapter 4", 2),
        ];

        let mut slice = LevelSink(Vec::new());
        parse_epub3_nav_to_sink(nav, &mut slice).expect("slice parser");
        assert_eq!(slice.0.len(), expected.len());
        for (actual, &(title, level)) in slice.0.iter().zip(expected.iter()) {
            assert_eq!(actual.0.as_str(), title);
            assert_eq!(actual.1, level, "slice level of {title}");
        }

        let mut source = SliceByteStream::new(nav.as_bytes());
        let mut stream = LevelSink(Vec::new());
        parse_epub3_nav_stream(&mut source, &mut stream).expect("stream parser");
        assert_eq!(stream.0.len(), expected.len());
        for (actual, &(title, level)) in stream.0.iter().zip(expected.iter()) {
            assert_eq!(actual.0.as_str(), title);
            assert_eq!(actual.1, level, "stream level of {title}");
        }
    }

    #[test]
    fn epub3_nav_without_epub_type_is_still_read() {
        // Older/minimal single-nav documents omit `epub:type`; those must still
        // parse as the table of contents.
        struct CountingSink(Vec<heapless::String<64>, 8>);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, title: &str, _href: &str, _level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let _ = t.push_str(title);
                self.0.push(t).map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"
            <html><body>
              <nav><ol>
                <li><a href="chapter1.xhtml">Introduction</a></li>
              </ol></nav>
            </body></html>
        "#;

        let mut sink = CountingSink(Vec::new());
        parse_epub3_nav_to_sink(nav, &mut sink).expect("nav parses");
        assert_eq!(sink.0.len(), 1);
        assert_eq!(sink.0[0].as_str(), "Introduction");
    }

    /// In a navigation document the `hidden` attribute keeps a list out of
    /// the content flow only, and a reading system's own table of contents
    /// still lists it. Both nav parsers read a hidden toc and its hidden
    /// sublist.
    #[test]
    fn epub3_nav_reads_entries_hidden_only_from_the_content_flow() {
        struct Titles(StdVec<std::string::String>);
        impl EpubTocSink for Titles {
            fn push_toc(&mut self, title: &str, _href: &str, _level: u8) -> Result<(), TocError> {
                self.0.push(title.into());
                Ok(())
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc" hidden=""><ol>
                <li><a href="chapter1.xhtml">One</a>
                  <ol hidden><li><a href="chapter1.xhtml#a">One A</a></li></ol>
                </li>
              </ol></nav>
            </body></html>
        "#;

        let mut slice = Titles(StdVec::new());
        parse_epub3_nav_to_sink(nav, &mut slice).expect("slice parses");
        let mut stream = Titles(StdVec::new());
        parse_epub3_nav_stream(&mut SliceByteStream::new(nav.as_bytes()), &mut stream)
            .expect("stream parses");
        assert_eq!(slice.0, ["One", "One A"]);
        assert_eq!(stream.0, slice.0);
    }

    #[test]
    fn epub3_nav_nested_hidden_subtrees_stay_hidden_until_the_outer_close() {
        struct TitleSink(Vec<heapless::String<64>, 8>);
        impl EpubTocSink for TitleSink {
            fn push_toc(&mut self, title: &str, _href: &str, _level: u8) -> Result<(), TocError> {
                let mut t = heapless::String::<64>::new();
                let _ = t.push_str(title);
                self.0.push(t).map_err(|_| TocError::TooManyItems)
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc"><ol>
                <li><a href="one.xhtml">One</a></li>
                <li aria-hidden="true"><a href="draft.xhtml">Draft</a>
                  <li><a href="inner.xhtml">Inner</a></li><li/>
                  <a href="tail.xhtml">Tail</a></li>
                <li><a href="two.xhtml">Two</a></li>
              </ol></nav>
            </body></html>
        "#;

        let mut sink = TitleSink(Vec::new());
        parse_epub3_nav_to_sink(nav, &mut sink).expect("nav parses");
        let titles: StdVec<&str> = sink.0.iter().map(|t| t.as_str()).collect();
        assert_eq!(titles, ["One", "Two"]);

        // The firmware builds its TOC through the streamed parser, fed in
        // whatever chunks the inflater hands it.
        for chunk_len in [1, 7, 64, nav.len()] {
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = Epub3NavStreamParser::new();
            let mut sink = TitleSink(Vec::new());
            for chunk in nav.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_nav(chunk, &mut parser, &mut sink)
                    .expect("nav streams");
            }
            tokenizer
                .finish_nav(&mut parser, &mut sink)
                .expect("nav streams");
            let titles: StdVec<&str> = sink.0.iter().map(|t| t.as_str()).collect();
            assert_eq!(titles, ["One", "Two"], "chunk_len={chunk_len}");
        }
    }

    #[test]
    fn epub3_nav_stream_skips_what_the_slice_parser_skips() {
        struct Titles(StdVec<std::string::String>);
        impl EpubTocSink for Titles {
            fn push_toc(&mut self, title: &str, _href: &str, _level: u8) -> Result<(), TocError> {
                self.0.push(title.into());
                Ok(())
            }
        }

        let nav = r#"
            <html><body>
              <nav epub:type="toc"><ol>
                <li><a href="one.xhtml">One</a></li>
                <svg><a href="art.xhtml">Art</a><svg><a href="inner-art.xhtml">Inner art</a></svg>
                  <a href="art-tail.xhtml">Art tail</a></svg>
                <script><a href="script.xhtml">Script</a></script>
                <li><span aria-hidden="true"/><a href="two.xhtml">Two</a></li>
                <DIV aria-hidden="true"><a href="upper.xhtml">Upper</a></div>
                <li title="CSS example: display:none"><a href="css.xhtml">CSS Examples</a></li>
                <li style="DISPLAY: none"><a href="styled.xhtml">Styled away</a></li>
                <li style="display:none/* comment */"><a href="draft.xhtml">Draft</a></li>
                <li style="visibility:hidden/* comment */"><a href="note.xhtml">Note</a></li>
                <li style="--marker:'/*';display:none"><a href="marker.xhtml">Marker</a></li>
                <li style="display:none; display:block"><a href="shown.xhtml">Shown</a></li>
                <li style="display:none; all:initial"><a href="reset.xhtml">Reset</a></li>
                <li><a href="three.xhtml">Three</a></li>
              </ol></nav>
            </body></html>
        "#;

        let mut slice = Titles(StdVec::new());
        parse_epub3_nav_to_sink(nav, &mut slice).expect("slice parses");
        let mut stream = Titles(StdVec::new());
        parse_epub3_nav_stream(&mut SliceByteStream::new(nav.as_bytes()), &mut stream)
            .expect("stream parses");
        assert_eq!(
            slice.0,
            ["One", "Two", "CSS Examples", "Shown", "Reset", "Three"]
        );
        assert_eq!(stream.0, slice.0);
    }

    #[test]
    fn epub3_nav_hidden_nesting_overflow_is_a_recoverable_error() {
        struct NoSink;
        impl EpubTocSink for NoSink {
            fn push_toc(&mut self, _t: &str, _h: &str, _l: u8) -> Result<(), TocError> {
                panic!("nothing in the hidden subtree is a TOC entry");
            }
        }

        let mut nav = std::string::String::from(r#"<body><nav><ol><div aria-hidden="true">"#);
        for _ in 1..u8::MAX {
            nav.push_str("<div>");
        }
        assert_eq!(parse_epub3_nav_to_sink(&nav, &mut NoSink), Ok(()));
        assert_eq!(
            parse_epub3_nav_stream(&mut SliceByteStream::new(nav.as_bytes()), &mut NoSink),
            Ok(())
        );
        nav.push_str("<div>");
        assert_eq!(
            parse_epub3_nav_to_sink(&nav, &mut NoSink),
            Err(TocError::NestingTooDeep)
        );
        assert_eq!(
            parse_epub3_nav_stream(&mut SliceByteStream::new(nav.as_bytes()), &mut NoSink),
            Err(TocStreamError::Toc(TocError::NestingTooDeep))
        );
    }

    #[test]
    fn epub2_ncx_stream_handles_ncx_larger_than_any_scratch_buffer() {
        // Build a synthetic NCX with 200 chapters of descriptive titles —
        // roughly 60 KB of XML, comfortably larger than any realistic in-RAM
        // scratch on the device. The streaming parser should still surface
        // every entry because peak memory is bounded by a single tag/title,
        // not the file size.
        use core::fmt::Write as _;
        let mut xml =
            std::string::String::from("<?xml version='1.0' encoding='utf-8'?><ncx><navMap>");
        for index in 0..200 {
            write!(
                xml,
                "<navPoint><navLabel><text>Chapter {:03}: The Long Title That Inflates File Size</text></navLabel><content src=\"chapter_{:03}.xhtml\"/></navPoint>",
                index, index
            )
            .unwrap();
        }
        xml.push_str("</navMap></ncx>");
        assert!(xml.len() > 24 * 1024, "fixture must exceed XHTML scratch");

        struct Sink {
            count: usize,
            last_title: heapless::String<128>,
        }
        impl EpubTocSink for Sink {
            fn push_toc(&mut self, title: &str, _href: &str, _level: u8) -> Result<(), TocError> {
                self.last_title.clear();
                let _ = self.last_title.push_str(title);
                self.count += 1;
                Ok(())
            }
        }

        let mut stream = SliceByteStream::new(xml.as_bytes());
        let mut sink = Sink {
            count: 0,
            last_title: heapless::String::new(),
        };
        parse_epub2_ncx_stream(&mut stream, &mut sink).expect("large ncx parses");

        assert_eq!(sink.count, 200);
        assert!(sink.last_title.as_str().starts_with("Chapter 199"));
    }

    #[test]
    fn epub2_ncx_stream_survives_tiny_read_chunks() {
        struct CountingSink(usize);
        impl EpubTocSink for CountingSink {
            fn push_toc(&mut self, _t: &str, _h: &str, _l: u8) -> Result<(), TocError> {
                self.0 += 1;
                Ok(())
            }
        }

        // Read one byte at a time to exercise tag-spanning-chunk-boundary.
        struct OneByteStream<'a> {
            bytes: &'a [u8],
            cursor: usize,
        }
        impl ByteStream for OneByteStream<'_> {
            type Error = ();
            fn read(&mut self, out: &mut [u8]) -> Result<usize, Self::Error> {
                if self.cursor >= self.bytes.len() || out.is_empty() {
                    return Ok(0);
                }
                out[0] = self.bytes[self.cursor];
                self.cursor += 1;
                Ok(1)
            }
        }

        let ncx = r#"<ncx><navMap>
            <navPoint><navLabel><text>One</text></navLabel><content src="a.xhtml"/></navPoint>
            <navPoint><navLabel><text>Two</text></navLabel><content src="b.xhtml"/></navPoint>
            <navPoint><navLabel><text>Three</text></navLabel><content src="c.xhtml"/></navPoint>
        </navMap></ncx>"#;

        let mut stream = OneByteStream {
            bytes: ncx.as_bytes(),
            cursor: 0,
        };
        let mut sink = CountingSink(0);
        parse_epub2_ncx_stream(&mut stream, &mut sink).expect("byte-by-byte parses");
        assert_eq!(sink.0, 3);
    }

    #[test]
    fn opf_parses_only_manifest_and_spine_sections() {
        let opf = r#"
            <package>
              <metadata><dc:title>The Time Machine</dc:title><dc:creator>H. G. Wells</dc:creator><dc:language>en-GB</dc:language><dc:language>fr</dc:language></metadata>
              <guide><reference type="cover" title="Cover" href="wrap0000.html"/><reference type="text" title="Start" href="text/start.xhtml#p1"/></guide>
              <manifest>
                <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
                <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
                <item id="chap1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
              </manifest>
              <spine toc="ncx"><itemref idref="chap1"/></spine>
              <item id="outside" href="wrong.xhtml" media-type="application/xhtml+xml"/>
            </package>
        "#;

        let mut arena = [0u8; 4096];
        let package = parse_opf(
            opf.as_bytes(),
            &mut arena,
            BookId(9),
            "/books/time.epub",
            42,
            "OPS/content.opf",
        )
        .expect("opf parses");

        assert_eq!(package.spine.len(), 1);
        assert_eq!(
            package.spine.get(0).unwrap().href.of(package.opf_text),
            "text/ch1.xhtml"
        );
        assert_eq!(package.text_reference_href, Some("text/start.xhtml"));
        assert_eq!(package.cover_page_href, Some("wrap0000.html"));
        assert_eq!(package.language, Some("en-GB"));
        assert_eq!(package.nav_href, Some("nav.xhtml"));
        assert_eq!(package.ncx_href, Some("toc.ncx"));
    }

    #[test]
    fn opf_falls_back_to_xhtml_manifest_when_spine_refs_do_not_resolve() {
        let opf = r#"
            <package>
              <metadata><dc:title>Loose Book</dc:title></metadata>
              <manifest>
                <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
                <item id="chap1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
                <item id="style" href="book.css" media-type="text/css"/>
              </manifest>
              <spine><itemref idref="missing"/></spine>
            </package>
        "#;

        let mut arena = [0u8; 4096];
        let package = parse_opf(
            opf.as_bytes(),
            &mut arena,
            BookId(11),
            "/books/loose.epub",
            42,
            "OPS/content.opf",
        )
        .expect("opf parses");

        assert_eq!(package.spine.len(), 1);
        assert_eq!(
            package.spine.get(0).unwrap().href.of(package.opf_text),
            "text/ch1.xhtml"
        );
    }

    /// An OPF with `chapters` spine items plus `extra` manifest-only items
    /// (images, CSS) that the reader never needs.
    fn large_opf(chapters: usize, extra: usize) -> std::string::String {
        let mut opf = std::string::String::from(
            "<?xml version=\"1.0\"?><package><metadata>\
             <dc:title>Pride &amp; Prejudice \u{2014} \u{dc}ber</dc:title>\
             <dc:creator>Jane Austen</dc:creator></metadata><manifest>",
        );
        for index in 0..extra {
            opf.push_str(&std::format!(
                "<item id=\"img{index}\" href=\"images/illustration-{index:05}.jpg\" \
                 media-type=\"image/jpeg\"/>\n"
            ));
        }
        for index in 0..chapters {
            opf.push_str(&std::format!(
                "<item id=\"ch{index}\" href=\"text/chapter-{index:04}.xhtml\" \
                 media-type=\"application/xhtml+xml\"/>\n"
            ));
        }
        opf.push_str("</manifest><spine toc=\"ncx\">");
        for index in 0..chapters {
            opf.push_str(&std::format!("<itemref idref=\"ch{index}\"/>"));
        }
        opf.push_str("</spine><guide><reference type=\"text\" href=\"text/chapter-0002.xhtml#x\"/></guide></package>");
        opf
    }

    fn parse_streamed_in_chunks<'a>(
        opf: &str,
        chunk: usize,
        arena: &'a mut [u8],
    ) -> Result<EpubPackage<'a>, EpubError> {
        parse_opf_streamed(
            |feed| {
                for piece in opf.as_bytes().chunks(chunk) {
                    feed(piece)?;
                }
                Ok(())
            },
            arena,
            BookId(1),
            "/books/big.epub",
            0,
            "OPS/content.opf",
        )
    }

    fn scan_cover_in_chunks(opf: &str, chunk: usize) -> OpfCover<std::string::String> {
        find_opf_cover_streamed(
            |feed| {
                for piece in opf.as_bytes().chunks(chunk) {
                    feed(piece)?;
                }
                Ok(())
            },
            |href| std::string::String::from(href),
        )
        .expect("the scan reads the package")
    }

    #[test]
    fn the_cover_scan_names_the_cover_the_package_parser_names() {
        let chapter = r#"<item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>"#;
        let declared = r#"<item id="front" href="art/front.png" media-type="image/png" properties="x cover-image"/>"#;
        let named_by_id = r#"<item id="Cover" href="art/one.jpg" media-type="image/jpeg"/>"#;
        let named_by_path = r#"<item id="i2" href="art/COVER-2.jpg" media-type="image/jpeg"/>"#;
        let cover_page =
            r#"<item id="cover" href="cover.xhtml" media-type="application/xhtml+xml"/>"#;
        let no_id =
            r#"<item href="art/cover.png" media-type="image/png" properties="cover-image"/>"#;
        let manifests: [(&[&str], Option<&str>); 7] = [
            (&[chapter, declared], Some("art/front.png")),
            (&[named_by_id, chapter, declared], Some("art/front.png")),
            (
                &[chapter, named_by_path, named_by_id],
                Some("art/COVER-2.jpg"),
            ),
            (&[named_by_id, named_by_path], Some("art/one.jpg")),
            (&[chapter, cover_page], None),
            (&[no_id, chapter], None),
            (&[chapter], None),
        ];
        for (items, cover) in manifests {
            let opf = std::format!(
                "<package><metadata><dc:title>T</dc:title></metadata><manifest>{}</manifest>\
                 <spine><itemref idref=\"c1\"/></spine></package>",
                items.concat()
            );
            let mut arena = [0u8; 4096];
            let package = parse_streamed_in_chunks(&opf, 64, &mut arena).expect("opf parses");
            assert_eq!(package.cover_href, cover, "{opf}");
            let expected = match cover {
                Some(href) => OpfCover::Found(std::string::String::from(href)),
                None => OpfCover::None,
            };
            for chunk in [1, 7, opf.len()] {
                assert_eq!(scan_cover_in_chunks(&opf, chunk), expected, "{opf}");
            }
        }
        // An item outside the manifest is no cover to either.
        let outside = std::format!("<package>{declared}<manifest>{chapter}</manifest></package>");
        assert_eq!(scan_cover_in_chunks(&outside, 16), OpfCover::None);
    }

    #[test]
    fn the_cover_scan_reports_unknown_on_manifest_or_item_overflow() {
        let padding = "x".repeat(1200);
        let declared = r#"<item id="front" href="art/front.png" media-type="image/png" properties="cover-image"/>"#;
        let named = r#"<item id="cover" href="art/named.jpg" media-type="image/jpeg"/>"#;
        let huge_item = std::format!(
            r#"<item id="front" data-pad="{padding}" href="art/huge.jpg" media-type="image/jpeg" properties="cover-image"/>"#
        );

        // Overflowed item carrying cover-image (alone and with a later named cover).
        let opf_item = std::format!("<package><manifest>{huge_item}</manifest></package>");
        assert_eq!(scan_cover_in_chunks(&opf_item, 128), OpfCover::Unknown);
        let opf_item_named =
            std::format!("<package><manifest>{huge_item}{named}</manifest></package>");
        assert_eq!(
            scan_cover_in_chunks(&opf_item_named, 128),
            OpfCover::Unknown
        );

        // Overflowed manifest start tag hides all items inside it.
        let opf_manifest = std::format!(
            "<package><manifest data-pad=\"{padding}\">{declared}</manifest></package>"
        );
        assert_eq!(scan_cover_in_chunks(&opf_manifest, 128), OpfCover::Unknown);

        // An overflowed item after an already-declared cover-image keeps the found cover.
        let opf_after_declared =
            std::format!("<package><manifest>{declared}{huge_item}</manifest></package>");
        assert_eq!(
            scan_cover_in_chunks(&opf_after_declared, 128),
            OpfCover::Found(std::string::String::from("art/front.png"))
        );

        // An overflowed tag outside manifest/item does not affect the result.
        let opf_meta = std::format!(
            "<package><metadata><meta data-pad=\"{padding}\" name=\"n\" content=\"c\"/></metadata>\
             <manifest>{declared}</manifest></package>"
        );
        assert_eq!(
            scan_cover_in_chunks(&opf_meta, 128),
            OpfCover::Found(std::string::String::from("art/front.png"))
        );

        // Unclosed overflowed <manifest> or <item> at EOF must still report Unknown.
        let unclosed_manifest = std::format!("<package><manifest data-pad=\"{padding}");
        assert_eq!(
            scan_cover_in_chunks(&unclosed_manifest, 128),
            OpfCover::Unknown
        );
        let unclosed_item =
            std::format!("<package><manifest><item id=\"front\" data-pad=\"{padding}");
        assert_eq!(scan_cover_in_chunks(&unclosed_item, 128), OpfCover::Unknown);
        let unclosed_item_after_named =
            std::format!("<package><manifest>{named}<item id=\"front\" data-pad=\"{padding}");
        assert_eq!(
            scan_cover_in_chunks(&unclosed_item_after_named, 128),
            OpfCover::Unknown
        );
    }

    #[test]
    fn the_cover_scan_finds_a_cover_the_arena_has_no_room_for() {
        // 520 chapters fill the reader's 16 KB arena before the cover item,
        // the last in the manifest, streams by.
        let mut opf = std::format!(
            "<package><metadata><dc:title>{}</dc:title></metadata><manifest>",
            "T".repeat(200)
        );
        for index in 0..520 {
            opf.push_str(&std::format!(
                "<item id=\"ch{index}\" href=\"Text/chapter-{index:04}.xhtml\" \
                 media-type=\"application/xhtml+xml\"/>"
            ));
        }
        let cover = std::format!("Images/{}.jpg", "front".repeat(13));
        opf.push_str(&std::format!(
            "<item id=\"art\" href=\"{cover}\" media-type=\"image/jpeg\" \
             properties=\"cover-image\"/></manifest><spine>"
        ));
        for index in 0..520 {
            opf.push_str(&std::format!("<itemref idref=\"ch{index}\"/>"));
        }
        opf.push_str("</spine></package>");

        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("opf parses");
        assert_eq!(package.cover_href, None, "the arena had no room for it");
        assert!(package.spine_truncated);

        assert_eq!(scan_cover_in_chunks(&opf, 512), OpfCover::Found(cover));
    }

    #[test]
    fn test_capped_opf() {
        let mut manifest = std::string::String::new();
        let mut spine = std::string::String::new();
        for n in 0..682 {
            manifest.push_str(&std::format!(r#"<item id="c{n}" href="{n}.x"/>"#));
            spine.push_str(&std::format!(r#"<itemref idref="c{n}"/>"#));
        }
        let opf = std::format!(
            r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="i"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="i">urn:capped</dc:identifier><dc:title>Capped</dc:title></metadata><manifest>{manifest}</manifest><spine>{spine}</spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_opf(opf.as_bytes(), &mut arena, BookId(1), "test", 0, "test.opf")
            .expect("parses");
        assert_eq!(package.spine.len(), 682);
        assert!(!package.spine_truncated);
    }

    #[test]
    fn opf_far_larger_than_the_arena_keeps_every_spine_item() {
        let opf = large_opf(150, 1200);
        assert!(opf.len() > 100_000, "fixture should dwarf the arena");
        for chunk in [1usize, 37, 4096] {
            let mut arena = [0u8; 16_384];
            let package = parse_streamed_in_chunks(&opf, chunk, &mut arena).expect("parses");
            assert_eq!(package.spine.len(), 150, "chunk {chunk}");
            assert!(!package.spine_truncated);
            assert_eq!(
                package.spine.get(0).unwrap().href.of(package.opf_text),
                "text/chapter-0000.xhtml"
            );
            assert_eq!(
                package.spine.get(149).unwrap().href.of(package.opf_text),
                "text/chapter-0149.xhtml"
            );
            assert_eq!(package.meta.title, "Pride & Prejudice \u{2014} \u{dc}ber");
            assert_eq!(package.meta.author, "Jane Austen");
            assert_eq!(package.text_reference_href, Some("text/chapter-0002.xhtml"));
        }
    }

    #[test]
    fn opf_spine_past_the_arena_is_flagged_truncated() {
        let opf = large_opf(1500, 0);
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert!(package.spine.len() > 300 && package.spine.len() < 1500);
        assert!(package.spine_truncated);
        // What was kept is the head of the spine, in order.
        let last = package.spine.len() - 1;
        assert_eq!(
            package.spine.get(last).unwrap().href.of(package.opf_text),
            std::format!("text/chapter-{last:04}.xhtml")
        );
    }

    #[test]
    fn a_spine_of_hundreds_of_items_fits_the_device_arena() {
        // An essay collection: 600 items, each its own XHTML file, with
        // bulky manifest ids and hundreds of images the spine never names.
        let mut opf = std::string::String::from(
            r#"<package><metadata><dc:title>Essays</dc:title></metadata><manifest>"#,
        );
        for index in 0..600 {
            opf.push_str(&std::format!(
                r#"<item id="essay-{index:04}-xhtml-content-document" href="text/essay-{index:04}.xhtml" media-type="application/xhtml+xml"/>"#
            ));
            opf.push_str(&std::format!(
                r#"<item id="figure-{index:04}" href="images/figure-{index:04}.png" media-type="image/png"/>"#
            ));
        }
        opf.push_str("</manifest><spine>");
        for index in (0..600).rev() {
            opf.push_str(&std::format!(
                r#"<itemref idref="essay-{index:04}-xhtml-content-document"/>"#
            ));
        }
        // A dangling itemref is skipped, as before.
        opf.push_str(r#"<itemref idref="missing"/></spine></package>"#);
        let mut arena = [0u8; 20 * 1024];
        let package = parse_streamed_in_chunks(&opf, 777, &mut arena).expect("parses");
        assert!(!package.spine_truncated);
        assert_eq!(package.spine.len(), 600);
        // Spine order, not manifest order.
        let href = |index: usize| package.spine.get(index).unwrap().href.of(package.opf_text);
        assert_eq!(href(0), "text/essay-0599.xhtml");
        assert_eq!(href(599), "text/essay-0000.xhtml");
        assert_eq!(
            package
                .spine
                .get(3)
                .unwrap()
                .media_type
                .of(package.opf_text),
            "application/xhtml+xml"
        );
    }

    #[test]
    fn opf_with_oversized_metadata_tag_does_not_mark_package_truncated() {
        let padding = "x".repeat(2048);
        let opf = std::format!(
            r#"<package><metadata><dc:title>Meta Test</dc:title><meta name="calibre:user_metadata:custom" content="{padding}"/></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c0"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(!package.spine_truncated);
    }

    #[test]
    fn opf_with_oversized_manifest_item_marks_package_truncated() {
        let padding = "x".repeat(1100);
        let opf = std::format!(
            r#"<package><metadata><dc:title>Overflow</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item id="c1" href="1.xhtml" media-type="application/xhtml+xml" data-extra="{padding}"/></manifest><spine><itemref idref="c0"/><itemref idref="c1"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(package.spine_truncated);
    }

    #[test]
    fn opf_with_oversized_unreferenced_manifest_item_does_not_mark_package_truncated() {
        let padding = "x".repeat(1100);
        let opf = std::format!(
            r#"<package><metadata><dc:title>Unreferenced Overflow</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item id="img" href="img.jpg" media-type="image/jpeg" data-extra="{padding}"/></manifest><spine><itemref idref="c0"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(!package.spine_truncated);
    }

    #[test]
    fn opf_with_oversized_unreferenced_manifest_item_late_id_does_not_mark_package_truncated() {
        let padding = "x".repeat(1100);
        let opf = std::format!(
            r#"<package><metadata><dc:title>Late ID</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item data-extra="{padding}" id="img" href="img.jpg" media-type="image/jpeg"/></manifest><spine><itemref idref="c0"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(!package.spine_truncated);
    }

    #[test]
    fn opf_fallback_with_oversized_auxiliary_image_does_not_mark_package_truncated() {
        let padding = "x".repeat(1100);
        let opf = std::format!(
            r#"<package><metadata><dc:title>Fallback Aux</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item id="img" href="img.jpg" media-type="image/jpeg" data-extra="{padding}"/></manifest><spine><itemref idref="missing"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(!package.spine_truncated);
    }

    #[test]
    fn opf_with_oversized_manifest_item_truncated_id_marks_package_truncated_when_slot_unresolved()
    {
        let long_id = std::format!("c1{}", "x".repeat(1100));
        let opf = std::format!(
            r#"<package><metadata><dc:title>Truncated ID</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item id="{long_id}" href="1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c0"/><itemref idref="{long_id}"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(package.spine_truncated);
    }

    #[test]
    fn opf_with_oversized_referenced_svg_item_marks_package_truncated() {
        let padding = "x".repeat(1100);
        let opf = std::format!(
            r#"<package><metadata><dc:title>SVG Spine</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item id="c1" href="1.svg" media-type="image/svg+xml" data-extra="{padding}"/></manifest><spine><itemref idref="c0"/><itemref idref="c1"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(package.spine_truncated);
    }

    #[test]
    fn opf_with_oversized_referenced_svg_truncated_media_type_marks_package_truncated() {
        let padding = "x".repeat(987);
        let opf = std::format!(
            r#"<package><metadata><dc:title>SVG Spine Truncated Media</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item data-extra="{padding}" media-type="image/svg+xml" id="c1" href="1.svg"/></manifest><spine><itemref idref="c0"/><itemref idref="c1"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(package.spine_truncated);
    }

    #[test]
    fn opf_fallback_with_oversized_unreferenced_svg_does_not_mark_package_truncated() {
        let padding = "x".repeat(1100);
        let opf = std::format!(
            r#"<package><metadata><dc:title>Fallback SVG</dc:title></metadata><manifest><item id="c0" href="0.xhtml" media-type="application/xhtml+xml"/><item id="art" href="cover.svg" media-type="image/svg+xml" data-extra="{padding}"/></manifest><spine><itemref idref="missing"/></spine></package>"#
        );
        let mut arena = [0u8; 16_384];
        let package = parse_streamed_in_chunks(&opf, 512, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 1);
        assert!(!package.spine_truncated);
    }

    #[test]
    fn opf_arena_exhaustion_is_flagged_not_silent() {
        let opf = large_opf(40, 0);
        let mut arena = [0u8; 600];
        let package = parse_streamed_in_chunks(&opf, 64, &mut arena).expect("parses");
        assert!(package.spine.len() < 40);
        assert!(package.spine_truncated);
    }

    #[test]
    fn self_closing_spine_is_not_flagged_truncated() {
        let opf = r#"<package><metadata><dc:title>Empty</dc:title></metadata><manifest/><spine/></package>"#;
        let mut arena = [0u8; 1024];
        let package = parse_streamed_in_chunks(opf, 64, &mut arena).expect("parses");
        assert_eq!(package.spine.len(), 0);
        assert!(!package.spine_truncated);
    }

    #[test]
    fn xhtml_skips_pagebreaks_comments_and_aria_hidden() {
        let xhtml = r#"
            <body>
              <!-- comment should not be text -->
              <?xml-stylesheet href="x.css"?>
              <span role="doc-pagebreak" aria-label="12">12</span>
              <span aria-hidden="true">hidden</span>
              <p>Visible&nbsp;text &amp; symbols</p>
            </body>
        "#;
        let mut blocks = heapless::Vec::<TextBlock<96>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Visible\u{a0}text & symbols");
    }

    #[test]
    fn xhtml_emits_ordered_list_markers() {
        let xhtml = "<body><ol><li>One</li><li>Two</li></ol></body>";
        let mut blocks = heapless::Vec::<TextBlock<96>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks[0].text, "1. One");
        assert_eq!(blocks[1].text, "2. Two");
    }

    #[test]
    fn xhtml_sink_splits_long_paragraph_without_dropping_words() {
        struct CountingSink {
            blocks: usize,
            words: usize,
        }
        impl XhtmlBlockSink for CountingSink {
            fn push_block(
                &mut self,
                text: &str,
                _role: TextRole,
                _style: FontStyle,
                _align: TextAlign,
                paragraph_end: bool,
                _logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                if text.is_empty() {
                    return Ok(());
                }
                self.blocks += 1;
                self.words += text.split_ascii_whitespace().count();
                assert!(self.blocks > 1 || !paragraph_end);
                Ok(())
            }
        }

        let mut xhtml = std::string::String::from("<body><p>");
        for _ in 0..180 {
            xhtml.push_str("word ");
        }
        xhtml.push_str("</p></body>");
        let mut sink = CountingSink {
            blocks: 0,
            words: 0,
        };

        xhtml_blocks_to_sink(&xhtml, None, &mut sink).expect("sink accepts chunks");

        assert!(sink.blocks > 1);
        assert_eq!(sink.words, 180);
    }

    #[test]
    fn xhtml_sink_does_not_split_word_when_buffer_flushes() {
        struct CollectingSink {
            text: std::string::String,
        }
        impl XhtmlBlockSink for CollectingSink {
            fn push_block(
                &mut self,
                text: &str,
                _role: TextRole,
                _style: FontStyle,
                _align: TextAlign,
                _paragraph_end: bool,
                _logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                self.text.push_str(text);
                Ok(())
            }
        }

        let mut xhtml = std::string::String::from("<body><p>");
        for _ in 0..80 {
            xhtml.push_str("filler ");
        }
        xhtml.push_str("Space, and a fourth, Time.</p></body>");
        let mut sink = CollectingSink {
            text: std::string::String::new(),
        };

        xhtml_blocks_to_sink(&xhtml, None, &mut sink).expect("sink accepts chunks");

        assert!(sink.text.contains("Space, and a fourth, Time."));
        assert!(!sink.text.contains(" a nd "));
    }

    #[test]
    fn xhtml_sink_does_not_split_inline_word_when_buffer_flushes() {
        struct CollectingSink {
            text: std::string::String,
        }
        impl XhtmlBlockSink for CollectingSink {
            fn push_block(
                &mut self,
                text: &str,
                _role: TextRole,
                _style: FontStyle,
                _align: TextAlign,
                _paragraph_end: bool,
                _logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                self.text.push_str(text);
                Ok(())
            }
        }

        let mut xhtml = std::string::String::from("<body><p>");
        for _ in 0..80 {
            xhtml.push_str("filler ");
        }
        xhtml.push_str("Space, <em>a</em>nd a fourth, Time.</p></body>");
        let mut sink = CollectingSink {
            text: std::string::String::new(),
        };

        xhtml_blocks_to_sink(&xhtml, None, &mut sink).expect("sink accepts chunks");

        assert!(sink.text.contains("Space, and a fourth, Time."));
        assert!(!sink.text.contains(" a nd "));
    }

    #[test]
    fn xhtml_keeps_inline_italic_inside_paragraph_block() {
        let xhtml = "<body><p>You must <em>follow</em> me carefully.</p></body>";
        let mut blocks = heapless::Vec::<TextBlock<96>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "You must follow me carefully.");
        assert_eq!(blocks[0].role, TextRole::Body);
    }

    #[test]
    fn xhtml_attaches_punctuation_after_inline_tag() {
        let xhtml = "<body><p>chairs, being his <em>patents</em>, embraced</p></body>";
        let mut blocks = heapless::Vec::<TextBlock<96>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "chairs, being his patents, embraced");
    }

    #[test]
    fn xhtml_does_not_split_word_across_inline_tag() {
        let xhtml = "<body><p>Space, <em>a</em>nd a fourth, Time.</p></body>";
        let mut blocks = heapless::Vec::<TextBlock<96>, 8>::new();

        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("blocks fit");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "Space, and a fourth, Time.");
    }

    #[test]
    fn zip_rejects_missing_entry() {
        let zip_bytes = stored_zip(&[("hello.txt", b"hi".as_slice())]);
        let archive = ZipArchive::new(&zip_bytes).expect("zip parses");

        assert_eq!(archive.find("missing.txt"), Err(ZipError::EntryNotFound));
    }

    #[test]
    fn zip_rejects_malformed_central_directory() {
        assert_eq!(
            ZipArchive::new(b"not a zip file").err(),
            Some(ZipError::MissingEndOfCentralDirectory)
        );
    }

    #[test]
    fn zip_reads_stored_entry() {
        let zip_bytes = stored_zip(&[("META-INF/container.xml", b"<container/>".as_slice())]);
        let archive = ZipArchive::new(&zip_bytes).expect("zip parses");
        let entry = archive
            .find("META-INF/container.xml")
            .expect("entry exists");
        let mut output = [0u8; 32];

        let len = archive.read_entry(entry, &mut output).expect("stored read");

        assert_eq!(&output[..len], b"<container/>");
    }

    #[test]
    fn zip_stream_reads_stored_entry_by_offset() {
        let zip_bytes = stored_zip(&[("OPS/package.opf", b"<package/>".as_slice())]);
        let mut tail = [0u8; 512];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let entry = stream
            .find_entry("OPS/package.opf", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut compressed = [0u8; 64];
        let mut output = [0u8; 64];

        let len = stream
            .read_entry(entry, &mut compressed, &mut output)
            .expect("entry read");

        assert_eq!(&output[..len], b"<package/>");
    }

    #[test]
    fn zip_stream_read_entry_to_sink_streams_full_inflate_output() {
        // 1.8 KB of plain text compressed to 54 bytes — small input, large
        // output. The window holds only 32 bytes, so the inflate has to keep
        // flushing buffered output many times after the compressed input is
        // fully consumed. Catches the "stop after first chunk" bug where the
        // inner loop exits on consumed==input_len even when flush=Finish has
        // more buffered output to drain.
        let plain: std::vec::Vec<u8> = b"abcdefghijklmnopqrstuvwxyz0123456789"
            .iter()
            .copied()
            .cycle()
            .take(1800)
            .collect();
        let deflated: &[u8] = &[
            75, 76, 74, 78, 73, 77, 75, 207, 200, 204, 202, 206, 201, 205, 203, 47, 40, 44, 42, 46,
            41, 45, 43, 175, 168, 172, 50, 48, 52, 50, 54, 49, 53, 51, 183, 176, 76, 28, 85, 51,
            170, 102, 84, 205, 168, 154, 81, 53, 163, 106, 134, 169, 26, 0,
        ];
        let zip_bytes = zip_with_methods(&[("OPS/long.xhtml", 8, deflated, &plain)]);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let entry = stream
            .find_entry("OPS/long.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut compressed = [0u8; 512];
        let mut window = [0u8; 32];
        let mut inflate = inflate_scratch();
        let mut collected: std::vec::Vec<u8> = std::vec::Vec::new();

        stream
            .read_entry_to_sink(entry, &mut compressed, &mut window, &mut inflate, |chunk| {
                collected.extend_from_slice(chunk);
                Ok(())
            })
            .expect("entry streams");

        assert_eq!(collected, plain);
    }

    #[test]
    fn zip_local_stream_read_entry_to_sink_streams_full_inflate_output() {
        // Forward-only twin of the ZipStream regression test above, with a
        // 16-byte input scratch on top so both dimensions chunk: compressed
        // bytes arrive across several fetches and the 32-byte window drains
        // many times per fetch.
        let plain: StdVec<u8> = b"abcdefghijklmnopqrstuvwxyz0123456789"
            .iter()
            .copied()
            .cycle()
            .take(1800)
            .collect();
        let deflated: &[u8] = &[
            75, 76, 74, 78, 73, 77, 75, 207, 200, 204, 202, 206, 201, 205, 203, 47, 40, 44, 42, 46,
            41, 45, 43, 175, 168, 172, 50, 48, 52, 50, 54, 49, 53, 51, 183, 176, 76, 28, 85, 51,
            170, 102, 84, 205, 168, 154, 81, 53, 163, 106, 134, 169, 26, 0,
        ];
        let zip_bytes = zip_with_methods(&[("OPS/long.xhtml", 8, deflated, &plain)]);
        let mut stream = ZipLocalStream::new(SliceStream {
            bytes: &zip_bytes,
            cursor: 0,
        });
        let entry = stream
            .find_entry("OPS/long.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut compressed = [0u8; 16];
        let mut window = [0u8; 32];
        let mut inflate = inflate_scratch();
        let mut collected: StdVec<u8> = StdVec::new();

        stream
            .read_entry_to_sink(entry, &mut compressed, &mut window, &mut inflate, |chunk| {
                collected.extend_from_slice(chunk);
                Ok(())
            })
            .expect("entry streams");

        assert_eq!(collected, plain);
    }

    #[test]
    fn zip_stream_read_entry_to_sink_drains_entries_larger_than_inflate_dictionary() {
        // 100 KB decompressed cycles the 32 KiB ring several times, in
        // partial pushes that do not line up with input chunk boundaries.
        // Catches the engine treating "no input consumed but output
        // written", or a ring-end stop, as failure.
        //
        // The 33-byte buffer no longer *stages* the deflate path — the
        // scratch's own ring does — but it still bounds it: nothing is
        // copied through the buffer, and no emitted chunk may exceed it.
        // Deflated bytes reach `emit` straight out of a 32 KiB ring, so
        // that bound holds only while the engine caps each decode by it.
        let plain: StdVec<u8> = (0u32..100_000)
            .map(|value| (value.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let deflated = miniz_oxide::deflate::compress_to_vec(&plain, 6);
        let zip_bytes = zip_with_methods(&[("OPS/huge.xhtml", 8, &deflated, &plain)]);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let entry = stream
            .find_entry("OPS/huge.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut compressed = [0u8; 1000];
        let mut window = [0u8; 33];
        let mut inflate = inflate_scratch();
        let mut collected: StdVec<u8> = StdVec::new();
        let mut widest_chunk = 0usize;

        stream
            .read_entry_to_sink(entry, &mut compressed, &mut window, &mut inflate, |chunk| {
                widest_chunk = widest_chunk.max(chunk.len());
                collected.extend_from_slice(chunk);
                Ok(())
            })
            .expect("entry streams");

        assert_eq!(collected, plain);
        assert!(
            widest_chunk <= window.len(),
            "emitted a {widest_chunk}-byte chunk into a {}-byte window",
            window.len()
        );
    }

    #[test]
    fn zip_stream_to_sink_rejects_a_zero_length_output_window() {
        // Zero makes no progress on either path, and the stored path would
        // spin on it forever: a read of zero bytes never shrinks `remaining`.
        let plain = b"whatever".as_slice();
        let deflated = miniz_oxide::deflate::compress_to_vec(plain, 6);
        let zip_bytes = zip_with_methods(&[
            ("OPS/stored.xhtml", 0, plain, plain),
            ("OPS/deflated.xhtml", 8, &deflated, plain),
        ]);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let mut inflate = inflate_scratch();

        for name in ["OPS/stored.xhtml", "OPS/deflated.xhtml"] {
            let entry = stream
                .find_entry(name, &mut [0u8; 46], &mut [0u8; 64])
                .expect("entry exists");
            let result =
                stream.read_entry_to_sink(entry, &mut [0u8; 64], &mut [], &mut inflate, |_| Ok(()));
            assert!(
                matches!(result, Err(ZipError::OutputTooSmall)),
                "{name} accepted an empty window: {result:?}"
            );
        }
    }

    #[test]
    fn zip_stream_does_not_decode_an_entry_against_the_previous_entrys_window() {
        // The 32 KiB ring is deliberately not cleared between entries, so
        // nothing but the decode flags stops a malformed entry from reading
        // what the last one left there. In miniz's wrapping mode a distance
        // is rejected only when it exceeds the whole ring, and the source is
        // computed by wrapping subtraction — so a first-operation match at
        // distance 32768 resolves to ring offset 0 and copies out the
        // previous entry. Zip deflate has no preset dictionary; no legal
        // entry reaches back before its own first byte.
        const MARKER: &[u8] = b"SECRET-PREVIOUS-ENTRY-BYTES\n";
        let mut marker_plain: StdVec<u8> = StdVec::new();
        while marker_plain.len() < 4096 {
            marker_plain.extend_from_slice(MARKER);
        }
        let marker_deflated = miniz_oxide::deflate::compress_to_vec(&marker_plain, 6);
        // Four maximal matches: 1032 bytes of whatever sits at the ring's
        // front, which is where the entry above left its marker.
        let attack_deflated = deflate_of_max_distance_matches(4);
        let attack_plain = [0u8; 4 * 258];

        let zip_bytes = zip_with_methods(&[
            ("OPS/first.xhtml", 8, &marker_deflated, &marker_plain),
            ("OPS/attack.xhtml", 8, &attack_deflated, &attack_plain),
        ]);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let mut compressed = [0u8; 512];
        let mut window = [0u8; 512];
        let mut inflate = inflate_scratch();

        let first = stream
            .find_entry("OPS/first.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut collected: StdVec<u8> = StdVec::new();
        stream
            .read_entry_to_sink(first, &mut compressed, &mut window, &mut inflate, |chunk| {
                collected.extend_from_slice(chunk);
                Ok(())
            })
            .expect("the first entry streams");
        assert_eq!(collected, marker_plain, "the ring should hold the marker");

        let attack = stream
            .find_entry("OPS/attack.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut leaked: StdVec<u8> = StdVec::new();
        let result = stream.read_entry_to_sink(
            attack,
            &mut compressed,
            &mut window,
            &mut inflate,
            |chunk| {
                leaked.extend_from_slice(chunk);
                Ok(())
            },
        );

        assert!(
            !leaked.windows(MARKER.len()).any(|run| run == MARKER),
            "the second entry emitted the first entry's bytes"
        );
        assert!(
            matches!(result, Err(ZipError::Inflate)),
            "a match reaching before the stream's first byte must fail it, got {result:?}"
        );
    }

    #[test]
    fn zip_stream_prefix_does_not_decode_against_the_previous_entrys_window() {
        // Same leak, through the prefix path, which runs its own decode loop.
        const MARKER: &[u8] = b"SECRET-PREFIX-ENTRY-BYTES\n";
        let mut marker_plain: StdVec<u8> = StdVec::new();
        while marker_plain.len() < 4096 {
            marker_plain.extend_from_slice(MARKER);
        }
        let marker_deflated = miniz_oxide::deflate::compress_to_vec(&marker_plain, 6);
        let attack_deflated = deflate_of_max_distance_matches(4);
        let attack_plain = [0u8; 4 * 258];

        let zip_bytes = zip_with_methods(&[
            ("OPS/first.xhtml", 8, &marker_deflated, &marker_plain),
            ("OPS/attack.xhtml", 8, &attack_deflated, &attack_plain),
        ]);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let mut compressed = [0u8; 512];
        let mut inflate = inflate_scratch();

        let first = stream
            .find_entry("OPS/first.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut resident = [0u8; 4200];
        let len = stream
            .read_entry_streamed(first, &mut compressed, &mut resident, &mut inflate)
            .expect("the first entry reads");
        assert_eq!(&resident[..len], &marker_plain[..]);

        let attack = stream
            .find_entry("OPS/attack.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut leaked = [0u8; 4 * 258];
        let result = stream.read_entry_streamed(attack, &mut compressed, &mut leaked, &mut inflate);

        assert!(
            !leaked.windows(MARKER.len()).any(|run| run == MARKER),
            "the prefix read emitted the first entry's bytes"
        );
        assert!(
            matches!(result, Err(ZipError::Inflate)),
            "a match reaching before the stream's first byte must fail it, got {result:?}"
        );
    }

    /// A raw-deflate stream whose whole content is `repeats` back-references
    /// at distance 32768 — the format's maximum — each 258 bytes long. From
    /// the first byte of a stream that reaches back before anything it has
    /// produced, so a decoder that honours the distance is reading somebody
    /// else's memory. Hand-built because no compressor will emit one.
    fn deflate_of_max_distance_matches(repeats: usize) -> StdVec<u8> {
        let mut bits = BitWriter::default();
        bits.push_bits(1, 1); // BFINAL
        bits.push_bits(1, 2); // BTYPE = 01, fixed Huffman
        for _ in 0..repeats {
            // Fixed literal/length code 285 — length 258, no extra bits — is
            // the 8-bit pattern 1100_0101.
            bits.push_code(0b1100_0101, 8);
            // Distance codes are plain 5-bit values; 29 covers 24577..=32768
            // with 13 extra bits carrying the offset into that range.
            bits.push_code(29, 5);
            bits.push_bits(32_768 - 24_577, 13);
        }
        bits.push_code(0, 7); // end of block, code 256
        bits.finish()
    }

    /// Just enough of a deflate bit packer for the fixture above.
    #[derive(Default)]
    struct BitWriter {
        bytes: StdVec<u8>,
        partial: u8,
        filled: u32,
    }

    impl BitWriter {
        /// Deflate packs plain integer fields low bit first.
        fn push_bits(&mut self, value: u32, count: u32) {
            for index in 0..count {
                self.push_bit((value >> index) & 1);
            }
        }

        /// Huffman codes go the other way: high bit of the code first.
        fn push_code(&mut self, code: u32, count: u32) {
            for index in (0..count).rev() {
                self.push_bit((code >> index) & 1);
            }
        }

        fn push_bit(&mut self, bit: u32) {
            self.partial |= (bit as u8) << self.filled;
            self.filled += 1;
            if self.filled == 8 {
                self.bytes.push(self.partial);
                self.partial = 0;
                self.filled = 0;
            }
        }

        fn finish(mut self) -> StdVec<u8> {
            if self.filled > 0 {
                self.bytes.push(self.partial);
            }
            self.bytes
        }
    }

    #[test]
    fn zip_stream_resolves_matches_that_reach_back_across_the_ring_wrap() {
        // The decoder's output buffer *is* its LZ77 window, so a match whose
        // distance reaches back past the ring's physical end has to read the
        // bytes that wrapped to the front. Near-random data (the test above)
        // barely exercises that: it compresses into short, close matches.
        //
        // A 30 KB random block repeated eight times does. Every repeat is one
        // match at distance 30,720 — just under the 32 KiB ceiling — so the
        // matches are long, near-maximal, and land at every offset relative
        // to the wrap. A ring the engine indexed wrongly returns garbage
        // here while still returning `Done`.
        let block: StdVec<u8> = (0u32..30_720)
            .map(|value| (value.wrapping_mul(2_246_822_519) >> 11) as u8)
            .collect();
        let mut plain: StdVec<u8> = StdVec::new();
        for _ in 0..8 {
            plain.extend_from_slice(&block);
        }
        let deflated = miniz_oxide::deflate::compress_to_vec(&plain, 6);
        assert!(
            deflated.len() < plain.len() / 4,
            "fixture must actually produce long matches, got {} from {}",
            deflated.len(),
            plain.len()
        );
        let zip_bytes = zip_with_methods(&[("OPS/repeat.xhtml", 8, &deflated, &plain)]);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let entry = stream
            .find_entry("OPS/repeat.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        // A compressed chunk far smaller than the ring, so decode resumes
        // mid-match at offsets unrelated to the wrap.
        let mut compressed = [0u8; 512];
        let mut window = [0u8; 64];
        let mut inflate = inflate_scratch();
        let mut collected: StdVec<u8> = StdVec::new();

        stream
            .read_entry_to_sink(entry, &mut compressed, &mut window, &mut inflate, |chunk| {
                collected.extend_from_slice(chunk);
                Ok(())
            })
            .expect("entry streams");

        assert_eq!(collected.len(), plain.len());
        assert!(collected == plain, "decoded bytes diverged from the source");
    }

    #[test]
    fn zip_stream_prefix_keeps_window_history_beyond_its_output_buffer() {
        // The prefix path caps how far the ring may run by the space left in
        // the caller's buffer, which is smaller than the window. History has
        // to survive that cap: a match reaching back further than `output`
        // is long must still resolve, because the ring holds it even though
        // the output buffer does not.
        let block: StdVec<u8> = (0u32..20_000)
            .map(|value| (value.wrapping_mul(2_654_435_761) >> 15) as u8)
            .collect();
        let mut plain: StdVec<u8> = StdVec::new();
        for _ in 0..3 {
            plain.extend_from_slice(&block);
        }
        let deflated = miniz_oxide::deflate::compress_to_vec(&plain, 6);
        let zip_bytes = zip_with_methods(&[("OPS/prefix.xhtml", 8, &deflated, &plain)]);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let entry = stream
            .find_entry("OPS/prefix.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut compressed = [0u8; 512];
        // Smaller than one block, so the second repeat's matches reach back
        // past everything this buffer can hold.
        let mut output = [0u8; 25_000];
        let mut inflate = inflate_scratch();

        let (len, complete) = stream
            .read_entry_prefix_streamed(entry, &mut compressed, &mut output, &mut inflate)
            .expect("prefix reads");

        assert_eq!(len, output.len(), "the prefix should fill its buffer");
        assert!(!complete, "the entry is larger than the buffer");
        assert!(
            output[..len] == plain[..len],
            "the prefix diverged from the source"
        );
    }

    #[test]
    fn zip_local_stream_prefix_stop_leaves_cursor_on_next_entry() {
        // A bounded prefix read stops mid-entry; the unread payload must be
        // skipped so the forward-only cursor lands on the next local header.
        let plain: StdVec<u8> = b"abcdefghijklmnopqrstuvwxyz0123456789"
            .iter()
            .copied()
            .cycle()
            .take(1800)
            .collect();
        let deflated: &[u8] = &[
            75, 76, 74, 78, 73, 77, 75, 207, 200, 204, 202, 206, 201, 205, 203, 47, 40, 44, 42, 46,
            41, 45, 43, 175, 168, 172, 50, 48, 52, 50, 54, 49, 53, 51, 183, 176, 76, 28, 85, 51,
            170, 102, 84, 205, 168, 154, 81, 53, 163, 106, 134, 169, 26, 0,
        ];
        let zip_bytes = zip_with_methods(&[
            ("OPS/big.xhtml", 8, deflated, &plain),
            ("OPS/next.xhtml", 0, b"tail entry", b"tail entry"),
        ]);
        let mut stream = ZipLocalStream::new(SliceStream {
            bytes: &zip_bytes,
            cursor: 0,
        });
        let entry = stream
            .find_entry("OPS/big.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("big entry exists");
        let mut compressed = [0u8; 16];
        let mut prefix = [0u8; 64];
        let mut inflate = inflate_scratch();

        let (len, complete) = stream
            .read_entry_prefix_streamed(entry, &mut compressed, &mut prefix, &mut inflate)
            .expect("prefix reads");
        assert_eq!(len, prefix.len());
        assert!(!complete);
        assert_eq!(&prefix[..len], &plain[..len]);

        let next = stream
            .find_entry("OPS/next.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("next entry found after prefix stop");
        let mut out = [0u8; 32];
        let read = stream
            .read_entry_streamed(next, &mut compressed, &mut out, &mut inflate)
            .expect("stored entry reads");
        assert_eq!(&out[..read], b"tail entry");
    }

    #[test]
    fn zip_stream_inflates_deflated_entry_in_small_chunks() {
        let plain = b"Large compressed member ".repeat(20);
        let deflated: &[u8] = &[
            243, 73, 44, 74, 79, 85, 72, 206, 207, 45, 40, 74, 45, 46, 78, 77, 81, 200, 77, 205,
            77, 74, 45, 82, 240, 25, 21, 31, 22, 226, 0,
        ];
        let zip_bytes = zip_with_methods(&[("OPS/chapter.xhtml", 8, deflated, plain.as_slice())]);
        let mut tail = [0u8; 512];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let entry = stream
            .find_entry("OPS/chapter.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut compressed = [0u8; 8];
        let mut output = [0u8; 512];
        let mut inflate = inflate_scratch();

        let len = stream
            .read_entry_streamed(entry, &mut compressed, &mut output, &mut inflate)
            .expect("entry read");

        assert_eq!(&output[..len], plain.as_slice());
    }

    #[test]
    fn zip_stream_returns_partial_prefix_when_output_fills() {
        let zip_bytes = stored_zip(&[("OPS/chapter.xhtml", b"0123456789abcdef".as_slice())]);
        let mut tail = [0u8; 512];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");
        let entry = stream
            .find_entry("OPS/chapter.xhtml", &mut [0u8; 46], &mut [0u8; 64])
            .expect("entry exists");
        let mut compressed = [0u8; 4];
        let mut output = [0u8; 8];
        let mut inflate = inflate_scratch();

        let (len, complete) = stream
            .read_entry_prefix_streamed(entry, &mut compressed, &mut output, &mut inflate)
            .expect("entry read");

        assert_eq!(len, 8);
        assert!(!complete);
        assert_eq!(&output, b"01234567");
    }

    #[test]
    fn streamed_xhtml_blocks_match_whole_document_parse_for_any_chunking() {
        // Rich enough to exercise every state-machine path: headings,
        // nested styles, lists, a table, br, img alt, skipped head/style/
        // script/nav/hidden content, entities, multi-byte UTF-8, and a
        // paragraph long enough to force a mid-block word-boundary flush.
        let mut long_para = std::string::String::new();
        for index in 0..80 {
            long_para.push_str(&std::format!("w{index:03}rd léng—thy "));
        }
        let xhtml = std::format!(
            r#"<?xml version="1.0"?><!DOCTYPE html><!-- comment -->
            <html><head><title>skip me</title><style>p {{ color: red; }}</style>
            <script>var x = "<p>not text</p>";</script></head>
            <body>
              <nav><ol><li>toc entry</li></ol></nav>
              <h1>Chapter &amp; Verse</h1>
              <p>Hello <em>soft &#233;</em> and <strong>bold <i>both</i></strong> end.</p>
              <p style="display:none">invisible</p>
              <blockquote>Quoted &hellip; text</blockquote>
              <ul><li>alpha</li><li>beta<ol><li>nested</li></ol></li></ul>
              <table style="margin-left: auto; margin-right: auto;">
                <tr><td>I</td><td>Intro 世界</td></tr>
              </table>
              <p>{long_para}</p>
              <p class="center">Centered<br/>after break</p>
              <img src="x.png" alt="A picture"/>
              <img src="y.png" alt="Café 世界"/>
              <p title="naïve">Titled</p>
              <span epub:type="pagebreak" title="12"></span>
            </body></html>"#
        );

        struct Recorder {
            fragments: StdVec<(std::string::String, TextRole, FontStyle, TextAlign, bool)>,
        }
        impl XhtmlBlockSink for Recorder {
            fn push_block(
                &mut self,
                text: &str,
                role: TextRole,
                style: FontStyle,
                align: TextAlign,
                paragraph_end: bool,
                _logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                self.fragments
                    .push((text.into(), role, style, align, paragraph_end));
                Ok(())
            }
        }

        let mut whole = Recorder {
            fragments: StdVec::new(),
        };
        xhtml_blocks_to_sink(&xhtml, None, &mut whole).expect("whole parse");
        assert!(whole.fragments.len() > 10, "doc should produce many blocks");

        for chunk_len in [1usize, 2, 3, 5, 7, 64, 4096] {
            let mut streamed = Recorder {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut streamed)
                    .expect("chunk feeds");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("finish");

            assert_eq!(
                whole.fragments, streamed.fragments,
                "chunk size {chunk_len} must not change emitted blocks"
            );
        }
    }

    /// A tag's bytes arrive one at a time and are read back as UTF-8, so an
    /// `alt` past ASCII comes out as the author wrote it. Read one byte per
    /// char it came out Latin-1: "CafÃ©", and a TOC href spelled that way
    /// matches no spine item.
    #[test]
    fn streamed_tag_attributes_keep_their_utf8() {
        let xhtml = r#"<body><img src="y.png" alt="Café 世界"/><p>text</p></body>"#;
        for chunk_len in [1usize, 2, 3, 4096] {
            let mut sink = RecordingSink {
                fragments: StdVec::new(),
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            for chunk in xhtml.as_bytes().chunks(chunk_len) {
                tokenizer
                    .feed_xhtml_blocks(chunk, &mut parser, None, &mut sink)
                    .expect("chunk feeds");
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut sink)
                .expect("finish");
            assert_eq!(sink.fragments[0].0, "Café 世界", "chunk size {chunk_len}");
        }

        // Bytes that are not UTF-8 inside a tag are skipped, as they are in
        // text, and the tag still reads: the page-break marker hides its
        // number, the heading keeps its role, and the image its placeholder.
        let mut sink = RecordingSink {
            fragments: StdVec::new(),
        };
        let mut tokenizer = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        let mut bytes = StdVec::from(&b"<body><p>before</p>"[..]);
        bytes.extend_from_slice(b"<span epub:type=\"pagebreak\" title=\"p\xE9\">12</span>");
        bytes.extend_from_slice(b"<h1 id=\"chap\xEEtre\">Heading</h1>");
        bytes.extend_from_slice(b"<img alt=\"Caf\xC3\x28 au lait\"/><p>after</p></body>");
        tokenizer
            .feed_xhtml_blocks(&bytes, &mut parser, None, &mut sink)
            .expect("feeds");
        tokenizer
            .finish_xhtml_blocks(&mut parser, &mut sink)
            .expect("finish");
        let texts: StdVec<&str> = sink.fragments.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(texts, ["before", "Heading", "Caf( au lait", "after"]);
        assert_eq!(sink.fragments[1].1, TextRole::Heading1);
    }

    #[test]
    fn zip_stream_indexes_oversized_central_directory() {
        // 16 entries x (46-byte header + 20-byte name) > 1 KB of central
        // directory against a 1 KB tail scratch: the whole directory no
        // longer fits, but all 16 index records (20 bytes each) do.
        let names: StdVec<std::string::String> = (0..16)
            .map(|index| std::format!("OPS/chapter-{index:02}.xhtml"))
            .collect();
        let bodies: StdVec<std::string::String> = (0..16)
            .map(|index| std::format!("body {index:02}"))
            .collect();
        let files: StdVec<(&str, &[u8])> = names
            .iter()
            .zip(bodies.iter())
            .map(|(name, body)| (name.as_str(), body.as_bytes()))
            .collect();
        let zip_bytes = stored_zip(&files);
        let mut tail = [0u8; 1024];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");

        for (name, body) in files.iter() {
            let entry = stream
                .find_entry(name, &mut [0u8; 46], &mut [0u8; 64])
                .expect("indexed entry found");
            let mut compressed = [0u8; 64];
            let mut output = [0u8; 64];
            let len = stream
                .read_entry(entry, &mut compressed, &mut output)
                .expect("entry read");
            assert_eq!(&output[..len], *body);
        }
        assert_eq!(
            stream
                .find_entry("OPS/missing.xhtml", &mut [0u8; 46], &mut [0u8; 64])
                .err(),
            Some(ZipError::EntryNotFound)
        );
    }

    #[test]
    fn zip_stream_partial_index_falls_back_to_the_walk() {
        // 128-byte scratch indexes only 6 of 10 entries; lookups past the
        // indexed prefix must still resolve through the directory walk.
        let names: StdVec<std::string::String> = (0..10)
            .map(|index| std::format!("OPS/chapter-{index:02}.xhtml"))
            .collect();
        let bodies: StdVec<std::string::String> = (0..10)
            .map(|index| std::format!("body {index:02}"))
            .collect();
        let files: StdVec<(&str, &[u8])> = names
            .iter()
            .zip(bodies.iter())
            .map(|(name, body)| (name.as_str(), body.as_bytes()))
            .collect();
        let zip_bytes = stored_zip(&files);
        let mut tail = [0u8; 128];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip_bytes }, &mut tail)
            .expect("stream zip parses");

        for (name, body) in files.iter() {
            let entry = stream
                .find_entry(name, &mut [0u8; 46], &mut [0u8; 64])
                .expect("entry found through index or walk");
            let mut compressed = [0u8; 64];
            let mut output = [0u8; 64];
            let len = stream
                .read_entry(entry, &mut compressed, &mut output)
                .expect("entry read");
            assert_eq!(&output[..len], *body);
        }
        assert_eq!(
            stream
                .find_entry("OPS/missing.xhtml", &mut [0u8; 46], &mut [0u8; 64])
                .err(),
            Some(ZipError::EntryNotFound)
        );
    }

    /// A reader that counts its reads, for the walk tests below.
    struct CountingReader<'a> {
        bytes: &'a [u8],
        reads: usize,
    }

    impl ReadAt for CountingReader<'_> {
        type Error = ();

        fn len(&mut self) -> Result<u32, Self::Error> {
            Ok(self.bytes.len() as u32)
        }

        fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<usize, Self::Error> {
            self.reads += 1;
            SliceReader { bytes: self.bytes }.read_at(offset, out)
        }
    }

    /// A book's worth of entries: chapters, a stylesheet, a JPEG cover
    /// (which the index does not hold), and `images` PNGs (one with a name
    /// longer than the index pass's 64-byte chunk) after them, as Gutenberg
    /// orders its ZIPs.
    fn book_zip(chapters: usize, images: usize) -> StdVec<u8> {
        let mut names: StdVec<std::string::String> = (0..chapters)
            .map(|index| std::format!("OEBPS/text/chapter-{index:03}.xhtml"))
            .collect();
        names.push("OEBPS/style.css".into());
        // Not an image the index holds.
        names.push("OEBPS/images/cover.svg".into());
        names.extend((0..images).map(|index| {
            if index == 0 {
                std::format!("OEBPS/images/{}-plate.PNG", "long".repeat(20))
            } else if index == 1 {
                "OEBPS/images/photo.jpeg".into()
            } else {
                std::format!("OEBPS/images/fig{index:03}.png")
            }
        }));
        let files: StdVec<(&str, &[u8])> = names
            .iter()
            .map(|name| (name.as_str(), name.as_bytes()))
            .collect();
        stored_zip(&files)
    }

    #[test]
    fn a_walk_visits_every_entry_whether_cached_indexed_or_streamed() {
        let zip = book_zip(40, 3);
        for tail_len in [8192usize, 1024, 200] {
            let mut tail = std::vec![0u8; tail_len];
            let mut stream =
                ZipStream::new(SliceReader { bytes: &zip }, &mut tail).expect("zip opens");
            let cached = tail_len == 8192;
            for buf_len in [46 + 60, 300, 4096] {
                let mut buf = std::vec![0xA5u8; buf_len];
                let mut names = StdVec::new();
                stream
                    .for_each_entry(&mut buf, &mut |entry| {
                        names.push(std::string::String::from(entry.name));
                        let found = stream_entry_matches(&zip, entry);
                        assert!(found, "{} is where the walk says", entry.name);
                        true
                    })
                    .expect("walk");
                // Every entry, except the long image name when its header
                // and name (149 bytes) do not fit a streaming walk's buffer.
                let expected = if cached || buf_len >= 149 { 45 } else { 44 };
                assert_eq!(names.len(), expected, "tail {tail_len} buf {buf_len}");
                assert_eq!(names[0], "OEBPS/text/chapter-000.xhtml");
            }
            let mut stops = 0;
            stream
                .for_each_entry(&mut [0u8; 512], &mut |_| {
                    stops += 1;
                    stops < 5
                })
                .unwrap();
            assert_eq!(stops, 5, "the walk stops when told");
        }
    }

    /// Whether `entry` matches the local header its offset names.
    fn stream_entry_matches(zip: &[u8], entry: &ZipEntry<'_>) -> bool {
        let at = entry.local_header_offset as usize;
        let name_len = u16::from_le_bytes([zip[at + 26], zip[at + 27]]) as usize;
        &zip[at + 30..at + 30 + name_len] == entry.name.as_bytes()
            && u32::from_le_bytes(zip[at + 18..at + 22].try_into().unwrap())
                == entry.compressed_size
    }

    #[test]
    fn image_entries_are_known_from_the_open_unless_the_index_was_cut_short() {
        // Cached: answered from RAM, no read beyond the open's.
        for (images, expected) in [(0, false), (2, true)] {
            let zip = book_zip(10, images);
            let mut tail = [0u8; 4096];
            let reader = CountingReader {
                bytes: &zip,
                reads: 0,
            };
            let mut stream = ZipStream::new(reader, &mut tail).unwrap();
            assert_eq!(stream.has_image_entries(&mut [0u8; 64]), Ok(expected));
            assert_eq!(stream.reader.reads, 2, "the EOCD and the directory");
        }
        // Indexed: the index pass saw every name, including the long one
        // read in pieces.
        for (images, expected) in [(0, false), (1, true), (3, true)] {
            let zip = book_zip(60, images);
            let mut tail = [0u8; 2048];
            let reader = CountingReader {
                bytes: &zip,
                reads: 0,
            };
            let mut stream = ZipStream::new(reader, &mut tail).unwrap();
            let opened = stream.reader.reads;
            assert_eq!(stream.has_image_entries(&mut [0u8; 64]), Ok(expected));
            assert_eq!(stream.reader.reads, opened, "no read past the open");
        }
        // An index cut short knows only an image it saw; otherwise one walk
        // settles it, through the caller's buffer, and is not repeated.
        for (images, expected) in [(0, false), (2, true)] {
            let zip = book_zip(60, images);
            let mut tail = [0u8; 400];
            let reader = CountingReader {
                bytes: &zip,
                reads: 0,
            };
            let mut stream = ZipStream::new(reader, &mut tail).unwrap();
            let opened = stream.reader.reads;
            let mut buf = [0u8; 2048];
            assert_eq!(stream.has_image_entries(&mut buf), Ok(expected));
            let walked = stream.reader.reads - opened;
            assert!((1..=4).contains(&walked), "{walked} reads");
            assert_eq!(stream.has_image_entries(&mut buf), Ok(expected));
            assert_eq!(stream.reader.reads - opened, walked);
        }
        // A forward-only reader cannot read an image back: it has none.
        let zip = book_zip(3, 2);
        let mut local = ZipLocalStream::new(SliceStream {
            bytes: &zip,
            cursor: 0,
        });
        assert_eq!(
            EpubZipOps::has_image_entries(&mut local, &mut [0u8; 64]),
            Ok(false)
        );
    }

    #[test]
    fn a_damaged_directory_fails_the_walk_without_panicking() {
        let zip = book_zip(30, 2);
        let central = zip.len()
            - 22
            - u32::from_le_bytes(zip[zip.len() - 10..zip.len() - 6].try_into().unwrap()) as usize;
        for (at, value) in [(central, 0u8), (central + 28, 0xff), (central + 29, 0xff)] {
            let mut damaged = zip.clone();
            damaged[at] = value;
            for tail_len in [8192usize, 300] {
                let mut tail = std::vec![0u8; tail_len];
                let Ok(mut stream) = ZipStream::new(SliceReader { bytes: &damaged }, &mut tail)
                else {
                    continue;
                };
                let result = stream.for_each_entry(&mut [0u8; 256], &mut |_| true);
                assert!(result.is_err(), "byte {at} tail {tail_len}");
            }
        }
    }

    /// Returns the offset of the end record in `zip`.
    fn eocd_of(zip: &[u8]) -> usize {
        zip.windows(4)
            .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
            .expect("an end record")
    }

    /// A book saved through a text conversion has its high bytes swapped
    /// for U+FFFD, and its end record can then point the directory
    /// gigabytes past the end of the file. The open returns
    /// BadCentralDirectory and reads nothing at that offset.
    #[test]
    fn a_directory_past_its_end_record_is_damage_and_is_not_read() {
        let zip = book_zip(30, 2);
        let eocd = eocd_of(&zip);
        let central_size = u32::from_le_bytes(zip[eocd + 12..eocd + 16].try_into().unwrap());
        // The cases start the directory far beyond the file and exactly at
        // its length, stop it one byte into the end record, and give it a
        // size where offset plus size wraps a u32.
        let cases = [
            (0xBFEF_0000u32, central_size),
            (zip.len() as u32, central_size),
            (eocd as u32 - central_size + 1, central_size),
            (1, u32::MAX),
        ];
        for (offset, size) in cases {
            let mut damaged = zip.clone();
            damaged[eocd + 12..eocd + 16].copy_from_slice(&size.to_le_bytes());
            damaged[eocd + 16..eocd + 20].copy_from_slice(&offset.to_le_bytes());
            for tail_len in [8192usize, 300] {
                let reads = core::cell::RefCell::new(StdVec::new());
                let mut tail = std::vec![0u8; tail_len];
                let opened = ZipStream::new(
                    LoggingReader {
                        bytes: &damaged,
                        reads: &reads,
                    },
                    &mut tail,
                );
                assert_eq!(
                    opened.err(),
                    Some(ZipError::BadCentralDirectory),
                    "offset {offset:#x} size {size:#x} tail {tail_len}"
                );
                let tail_start = damaged.len() as u32 - tail_len.min(damaged.len()) as u32;
                assert!(
                    reads.borrow().iter().all(|at| *at >= tail_start),
                    "only the tail was read: {:?}",
                    reads.borrow()
                );
            }
        }
    }

    /// A directory ending exactly where its end record starts is the normal
    /// layout, and opens.
    #[test]
    fn a_directory_ending_at_its_end_record_opens() {
        let zip = book_zip(30, 2);
        let eocd = eocd_of(&zip);
        let size = u32::from_le_bytes(zip[eocd + 12..eocd + 16].try_into().unwrap());
        let offset = u32::from_le_bytes(zip[eocd + 16..eocd + 20].try_into().unwrap());
        assert_eq!(
            offset + size,
            eocd as u32,
            "the fixture is the normal layout"
        );
        for tail_len in [8192usize, 300] {
            let mut tail = std::vec![0u8; tail_len];
            assert!(ZipStream::new(SliceReader { bytes: &zip }, &mut tail).is_ok());
        }
    }

    /// Whether the index pass, which sees each name in 64-byte pieces,
    /// finds an image among `names` without any read past the open.
    fn indexed_images(names: &[&str]) -> bool {
        let files: StdVec<(&str, &[u8])> = names.iter().map(|name| (*name, &b"x"[..])).collect();
        let zip = stored_zip(&files);
        // Too small to cache the directory, big enough to index it whole.
        let mut tail = [0u8; 200];
        let reader = CountingReader {
            bytes: &zip,
            reads: 0,
        };
        let mut stream = ZipStream::new(reader, &mut tail).unwrap();
        assert!(
            matches!(stream.lookup, CentralLookup::Indexed { complete: true, .. }),
            "the index pass saw every name"
        );
        let opened = stream.reader.reads;
        let found = stream.has_image_entries(&mut [0u8; 64]).unwrap();
        assert_eq!(stream.reader.reads, opened);
        // A walk, which reads each name whole, agrees.
        let mut walked = false;
        stream
            .for_each_entry(&mut [0u8; 512], &mut |entry| {
                walked |= crate::image::index::is_image_path(entry.name);
                true
            })
            .unwrap();
        assert_eq!(found, walked, "{names:?}");
        found
    }

    #[test]
    fn the_index_pass_finds_an_extension_across_its_name_pieces() {
        let filler = [
            "OEBPS/a.xhtml",
            "OEBPS/b.xhtml",
            "OEBPS/c.xhtml",
            "OEBPS/d.xhtml",
        ];
        // 65 to 67 bytes: a 64-byte first piece would leave only "g",
        // "ng" or "png" for the last.
        for extra in 0..3 {
            let name = std::format!("OEBPS/images/{}.png", "p".repeat(48 + extra));
            assert_eq!(name.len(), 65 + extra);
            let mut names = filler.to_vec();
            names.push(&name);
            assert!(indexed_images(&names), "{} bytes", name.len());
        }
        // A character split across two pieces is still UTF-8.
        // 130 bytes: pieces of 2, 64 and 64, the é at 65 and 66.
        let accented = std::format!("OEBPS/images/{}é{}.png", "a".repeat(52), "b".repeat(59));
        assert_eq!(accented.len(), 130);
        assert!(!accented.is_char_boundary(66), "the é straddles the pieces");
        let mut names = filler.to_vec();
        names.push(&accented);
        assert!(indexed_images(&names));
        assert!(!indexed_images(&filler));
    }

    #[test]
    fn a_name_that_is_not_utf8_is_no_image_to_the_open_or_the_walk() {
        for prefix_len in [3usize, 60, 70] {
            let mut name = b"OEBPS/".to_vec();
            name.extend(std::iter::repeat_n(b'x', prefix_len));
            name.push(0xff);
            name.extend_from_slice(b".png");
            let zip = {
                let names = ["OEBPS/a.xhtml", "OEBPS/b.xhtml", "OEBPS/c.xhtml"];
                let mut files: StdVec<(&str, &[u8])> =
                    names.iter().map(|name| (*name, &b"x"[..])).collect();
                // stored_zip takes names as text; write the bad name after.
                files.push(("OEBPS/z", &b"x"[..]));
                let mut zip = stored_zip(&files);
                let at = zip.windows(7).rposition(|w| w == b"OEBPS/z").unwrap();
                let mut patched = zip[..at].to_vec();
                // Only the central copy needs the bad name: the open and
                // the walk read nothing else. Keep its length in step.
                let length_at = at - 46 + 28;
                patched[length_at..length_at + 2]
                    .copy_from_slice(&(name.len() as u16).to_le_bytes());
                patched.extend_from_slice(&name);
                let rest = zip.split_off(at + 7);
                let central_size_at = rest.len() - 22 + 12;
                let mut rest = rest;
                let size = u32::from_le_bytes(
                    rest[central_size_at..central_size_at + 4]
                        .try_into()
                        .unwrap(),
                ) + name.len() as u32
                    - 7;
                rest[central_size_at..central_size_at + 4].copy_from_slice(&size.to_le_bytes());
                patched.extend_from_slice(&rest);
                patched
            };
            for tail_len in [4096usize, 300] {
                let mut tail = std::vec![0u8; tail_len];
                let mut stream = ZipStream::new(SliceReader { bytes: &zip }, &mut tail).unwrap();
                assert_eq!(
                    stream.has_image_entries(&mut [0u8; 512]),
                    Ok(false),
                    "prefix {prefix_len} tail {tail_len}"
                );
            }
        }
    }

    /// A reader whose reads starting in `fails` fail, as a card's can.
    struct FailingReader<'a> {
        bytes: &'a [u8],
        fails: core::ops::Range<u32>,
    }

    impl ReadAt for FailingReader<'_> {
        type Error = ();

        fn len(&mut self) -> Result<u32, Self::Error> {
            Ok(self.bytes.len() as u32)
        }

        fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<usize, Self::Error> {
            if self.fails.contains(&offset) {
                return Err(());
            }
            SliceReader { bytes: self.bytes }.read_at(offset, out)
        }
    }

    #[test]
    fn reading_an_entry_by_offset_tells_damage_from_a_failed_read() {
        let png = b"\x89PNG\r\n\x1a\n0123456789abcdefghijklmnopqrstuvwxyz";
        let mut deflated = std::vec![0x01, png.len() as u8, 0, !(png.len() as u8), 0xff];
        deflated.extend_from_slice(png);
        // Empty stored blocks that never finish: a stream that reads on
        // and on without producing a byte.
        let endless: StdVec<u8> = std::iter::repeat_n([0u8, 0, 0, 0xff, 0xff], 2000)
            .flatten()
            .collect();
        let zip = zip_with_methods(&[
            ("a.png", 0, png, png),
            ("b.png", 8, &deflated, png),
            ("c.png", 8, &endless, png),
            ("d.png", 9, png, png),
        ]);
        let mut tail = [0u8; 4096];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip }, &mut tail).unwrap();
        let entry = |stream: &mut ZipStream<'_, SliceReader<'_>>, name: &str| {
            stream
                .find_entry(name, &mut [0u8; 46], &mut [0u8; 64])
                .unwrap()
        };
        let read =
            |stream: &mut ZipStream<'_, SliceReader<'_>>, entry: OwnedZipEntry, name: &str| {
                let mut input = [0xa5u8; 512];
                let mut output = [0xa5u8; 33];
                let mut inflate = inflate_scratch();
                let mut prefix = Prefix {
                    bytes: StdVec::new(),
                    want: 33,
                };
                stream
                    .visit_entry_start(
                        entry,
                        &mut |found| found == name.as_bytes(),
                        &mut input,
                        &mut output,
                        &mut inflate,
                        4096,
                        &mut prefix,
                    )
                    .map(|()| prefix.bytes)
            };
        for name in ["a.png", "b.png"] {
            let found = entry(&mut stream, name);
            assert_eq!(
                read(&mut stream, found, name).unwrap(),
                &png[..33],
                "{name}"
            );
        }
        let c = entry(&mut stream, "c.png");
        assert_eq!(read(&mut stream, c, "c.png"), Err(ZipError::Inflate));
        let d = entry(&mut stream, "d.png");
        assert_eq!(
            read(&mut stream, d, "d.png"),
            Err(ZipError::UnsupportedCompression)
        );
        // The header names another entry, or the offset or the data runs
        // past the archive's end: damage, not a failed read.
        let a = entry(&mut stream, "a.png");
        assert_eq!(read(&mut stream, a, "b.png"), Err(ZipError::BadLocalHeader));
        for damaged in [
            OwnedZipEntry {
                local_header_offset: zip.len() as u32 - 10,
                ..a
            },
            OwnedZipEntry {
                local_header_offset: u32::MAX - 4,
                ..a
            },
            OwnedZipEntry {
                compressed_size: zip.len() as u32,
                ..a
            },
            OwnedZipEntry {
                local_header_offset: a.local_header_offset + 1,
                ..a
            },
        ] {
            assert_eq!(
                read(&mut stream, damaged, "a.png"),
                Err(ZipError::BadLocalHeader),
                "{damaged:?}"
            );
        }
        // A read that fails is only that, worth trying again.
        let b = entry(&mut stream, "b.png");
        let mut tail = [0u8; 4096];
        let mut failing = ZipStream::new(
            FailingReader {
                bytes: &zip,
                fails: b.local_header_offset..b.local_header_offset + 64,
            },
            &mut tail,
        )
        .unwrap();
        let mut input = [0u8; 512];
        let mut output = [0u8; 33];
        let mut inflate = inflate_scratch();
        let mut prefix = Prefix {
            bytes: StdVec::new(),
            want: 33,
        };
        assert_eq!(
            failing.visit_entry_start(
                b,
                &mut |_| true,
                &mut input,
                &mut output,
                &mut inflate,
                4096,
                &mut prefix,
            ),
            Err(ZipError::Io)
        );
    }

    /// Collects an entry's first `want` bytes.
    struct Prefix {
        bytes: StdVec<u8>,
        want: usize,
    }

    impl EntryVisitor for Prefix {
        fn take(&mut self, bytes: &[u8]) -> bool {
            let n = (self.want - self.bytes.len()).min(bytes.len());
            self.bytes.extend_from_slice(&bytes[..n]);
            self.bytes.len() < self.want
        }
    }

    /// Takes 4 bytes at every 1,000th offset and passes over the rest.
    struct Sampler {
        seen: StdVec<(u32, u8)>,
        at: u32,
        skip: u32,
    }

    impl EntryVisitor for Sampler {
        fn take(&mut self, bytes: &[u8]) -> bool {
            for &byte in bytes {
                if self.skip > 0 {
                    self.skip -= 1;
                } else {
                    self.seen.push((self.at, byte));
                    if self.at % 1000 == 3 {
                        self.skip = 996;
                    }
                }
                self.at += 1;
            }
            self.seen.len() < 40
        }

        fn skippable(&self) -> u32 {
            self.skip
        }

        fn skip(&mut self, n: u32) {
            self.skip -= n;
            self.at += n;
        }
    }

    /// A reader that records where each read starts.
    struct LoggingReader<'a> {
        bytes: &'a [u8],
        reads: &'a core::cell::RefCell<StdVec<u32>>,
    }

    impl ReadAt for LoggingReader<'_> {
        type Error = ();

        fn len(&mut self) -> Result<u32, Self::Error> {
            Ok(self.bytes.len() as u32)
        }

        fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<usize, Self::Error> {
            self.reads.borrow_mut().push(offset);
            SliceReader { bytes: self.bytes }.read_at(offset, out)
        }
    }

    /// A JPEG of nothing but maximal APP1 segments deflates about 1,000
    /// to 1: under a 256 KB cap on compressed bytes it would inflate to a
    /// quarter of a GB. The cap holds for inflated bytes too, and the
    /// probe fails there.
    #[test]
    fn a_deflated_probe_stops_at_the_cap_on_inflated_bytes() {
        let mut bomb = std::vec![0xFF, 0xD8];
        for _ in 0..64 {
            bomb.extend_from_slice(&[0xFF, 0xE1, 0xFF, 0xFF]);
            bomb.extend(std::iter::repeat_n(0u8, 65_533));
        }
        let deflated = miniz_oxide::deflate::compress_to_vec(&bomb, 9);
        assert!(deflated.len() * 500 < bomb.len(), "{}", deflated.len());
        let zip = zip_with_methods(&[("bomb.jpg", 8, &deflated, &bomb)]);
        let mut tail = [0u8; 4096];
        let mut stream = ZipStream::new(SliceReader { bytes: &zip }, &mut tail).unwrap();
        let entry = stream
            .find_entry("bomb.jpg", &mut [0u8; 46], &mut [0u8; 64])
            .unwrap();
        struct Counting(crate::image::index::ImageProber, usize);
        impl EntryVisitor for Counting {
            fn take(&mut self, bytes: &[u8]) -> bool {
                self.1 += bytes.len();
                self.0.take(bytes)
            }
        }
        let mut prober = Counting(crate::image::index::ImageProber::new(), 0);
        let cap = 256 * 1024;
        let result = stream.visit_entry_start(
            entry,
            &mut |_| true,
            &mut [0u8; 512],
            &mut [0u8; 512],
            &mut inflate_scratch(),
            cap,
            &mut prober,
        );
        assert_eq!(result, Err(ZipError::OutputTooSmall));
        assert!(
            (cap as usize..cap as usize + 512).contains(&prober.1),
            "{}",
            prober.1
        );
        assert_eq!(
            prober.0.finish().status,
            crate::image::index::ProbeStatus::Failed
        );
    }

    #[test]
    fn a_stored_entry_is_not_read_where_the_visitor_skips() {
        let data: StdVec<u8> = (0..20_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut deflated = StdVec::new();
        for piece in data.chunks(65_535) {
            deflated.push(0);
            deflated.extend_from_slice(&(piece.len() as u16).to_le_bytes());
            deflated.extend_from_slice(&(!(piece.len() as u16)).to_le_bytes());
            deflated.extend_from_slice(piece);
        }
        deflated.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
        let zip = zip_with_methods(&[("s.bin", 0, &data, &data), ("d.bin", 8, &deflated, &data)]);
        let expected: StdVec<(u32, u8)> = (0..10u32)
            .flat_map(|k| (0..4).map(move |i| k * 1000 + i))
            .map(|at| (at, data[at as usize]))
            .collect();
        for name in ["s.bin", "d.bin"] {
            let reads = core::cell::RefCell::new(StdVec::new());
            let mut tail = [0u8; 4096];
            let mut stream = ZipStream::new(
                LoggingReader {
                    bytes: &zip,
                    reads: &reads,
                },
                &mut tail,
            )
            .unwrap();
            let entry = stream
                .find_entry(name, &mut [0u8; 46], &mut [0u8; 64])
                .unwrap();
            reads.borrow_mut().clear();
            let mut sampler = Sampler {
                seen: StdVec::new(),
                at: 0,
                skip: 0,
            };
            stream
                .visit_entry_start(
                    entry,
                    &mut |found| found == name.as_bytes(),
                    &mut [0u8; 64],
                    &mut [0u8; 100],
                    &mut inflate_scratch(),
                    1 << 20,
                    &mut sampler,
                )
                .unwrap();
            assert_eq!(sampler.seen, expected, "{name}");
            let data_reads = reads.borrow().len();
            if name == "s.bin" {
                // The local header, its name, then one read per sample.
                assert_eq!(data_reads, 2 + 10, "{:?}", reads.borrow());
            } else {
                // Deflated: everything up to the last sample is read.
                assert!(data_reads > 100, "{data_reads}");
            }
        }
    }

    #[test]
    fn a_zlib_stream_inflates_through_the_ring_in_bounded_steps() {
        use miniz_oxide::deflate::compress_to_vec_zlib;
        let plain: StdVec<u8> = (0..100_000u32)
            .map(|i| (i * 31 % 17) as u8 + b'a')
            .collect();
        let zlib = compress_to_vec_zlib(&plain, 6);
        let mut scratch = inflate_scratch();
        for (piece, step) in [(zlib.len(), 4096usize), (7, 300), (1, 1)] {
            scratch.begin_zlib().unwrap();
            let mut out = StdVec::new();
            let mut done = false;
            for (index, part) in zlib.chunks(piece).enumerate() {
                let more = (index + 1) * piece < zlib.len();
                let mut rest = part;
                loop {
                    let mut ring = scratch.zlib_ring().unwrap();
                    let (status, used, produced) = ring.inflate(rest, step, more);
                    assert!(produced.len() <= step);
                    out.extend_from_slice(produced);
                    rest = &rest[used..];
                    match status {
                        TINFLStatus::Done => {
                            done = true;
                            break;
                        }
                        TINFLStatus::HasMoreOutput => {}
                        TINFLStatus::NeedsMoreInput => break,
                        other => panic!("{other:?} at piece {piece} step {step}"),
                    }
                }
                if done {
                    break;
                }
            }
            assert!(done, "piece {piece} step {step}");
            assert_eq!(out, plain, "piece {piece} step {step}");
        }
        // A stream cut short ends rather than waits once `more_input` is
        // withheld, and nothing is produced past what the bytes hold.
        scratch.begin_zlib().unwrap();
        let mut rest = &zlib[..zlib.len() / 2];
        let mut out = 0usize;
        // A step stops at the ring's physical end, so the cut takes a few.
        loop {
            let mut ring = scratch.zlib_ring().unwrap();
            let (status, used, produced) = ring.inflate(rest, 1 << 20, true);
            rest = &rest[used..];
            out += produced.len();
            match status {
                TINFLStatus::HasMoreOutput => {}
                TINFLStatus::NeedsMoreInput => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(rest.is_empty());
        let mut status = TINFLStatus::HasMoreOutput;
        while status == TINFLStatus::HasMoreOutput {
            let mut ring = scratch.zlib_ring().unwrap();
            let (next, _, produced) = ring.inflate(&[], 1 << 20, false);
            out += produced.len();
            status = next;
        }
        assert_eq!(status, TINFLStatus::FailedCannotMakeProgress);
        assert!(out < plain.len());
        // A scratch nobody prepared has no stream to start.
        assert_eq!(
            ZipInflateScratch::new().begin_zlib(),
            Err(ZipError::Inflate)
        );
        assert!(ZipInflateScratch::new().zlib_ring().is_none());
    }

    /// A scratch with a decoder already adopted. `prepare` wants a `'static`
    /// decoder because firmware's lives in a `StaticCell`; a test leaks one,
    /// which costs nothing in a process that is about to exit.
    fn inflate_scratch() -> ZipInflateScratch {
        let mut scratch = ZipInflateScratch::new();
        scratch.prepare(StdBox::leak(StdBox::new(DecompressorOxide::new())));
        scratch
    }

    fn stored_zip(files: &[(&str, &[u8])]) -> StdVec<u8> {
        let entries: StdVec<_> = files
            .iter()
            .map(|(name, data)| (*name, 0, *data, *data))
            .collect();
        zip_with_methods(&entries)
    }

    fn zip_with_methods(files: &[(&str, u16, &[u8], &[u8])]) -> StdVec<u8> {
        let mut bytes = StdVec::new();
        let mut central = StdVec::new();
        let mut offsets = StdVec::new();

        for (name, method, compressed, plain) in files {
            offsets.push(bytes.len() as u32);
            push_u32(&mut bytes, 0x0403_4b50);
            push_u16(&mut bytes, 20);
            push_u16(&mut bytes, 0);
            push_u16(&mut bytes, *method);
            push_u16(&mut bytes, 0);
            push_u16(&mut bytes, 0);
            push_u32(&mut bytes, 0);
            push_u32(&mut bytes, compressed.len() as u32);
            push_u32(&mut bytes, plain.len() as u32);
            push_u16(&mut bytes, name.len() as u16);
            push_u16(&mut bytes, 0);
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(compressed);
        }

        for ((name, method, compressed, plain), offset) in files.iter().zip(offsets.iter()) {
            push_u32(&mut central, 0x0201_4b50);
            push_u16(&mut central, 20);
            push_u16(&mut central, 20);
            push_u16(&mut central, 0);
            push_u16(&mut central, *method);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, 0);
            push_u32(&mut central, compressed.len() as u32);
            push_u32(&mut central, plain.len() as u32);
            push_u16(&mut central, name.len() as u16);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, 0);
            push_u32(&mut central, *offset);
            central.extend_from_slice(name.as_bytes());
        }

        let central_offset = bytes.len() as u32;
        let central_size = central.len() as u32;
        bytes.extend_from_slice(&central);
        push_u32(&mut bytes, 0x0605_4b50);
        push_u16(&mut bytes, 0);
        push_u16(&mut bytes, 0);
        push_u16(&mut bytes, files.len() as u16);
        push_u16(&mut bytes, files.len() as u16);
        push_u32(&mut bytes, central_size);
        push_u32(&mut bytes, central_offset);
        push_u16(&mut bytes, 0);
        bytes
    }

    fn push_u16(bytes: &mut StdVec<u8>, value: u16) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32(bytes: &mut StdVec<u8>, value: u32) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn test_load_container_xml_and_find_opf_path_requires_4096_capacity() {
        let mut container_content = StdVec::new();
        container_content.extend_from_slice(b"<?xml version=\"1.0\"?>\n<container version=\"1.0\" xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\">\n  <rootfiles>\n    <rootfile full-path=\"OEBPS/content.opf\" media-type=\"application/oebps-package+xml\"/>\n  </rootfiles>\n  <!-- ");
        while container_content.len() < 4092 {
            container_content.push(b'a');
        }
        container_content.extend_from_slice(b" -->");
        assert_eq!(container_content.len(), 4096);

        let zip_bytes = stored_zip(&[("META-INF/container.xml", container_content.as_slice())]);

        let mut header_scratch = [0u8; 46];
        let mut name_scratch = [0u8; 256];
        let mut compressed_scratch = [0u8; 1024];
        let mut zip_inflate = inflate_scratch();
        let mut opf_path_buf = heapless::String::<256>::new();

        // 1. With 3840 bytes (the regression limit), it must fail with OutputTooSmall
        let mut zip_small = ZipLocalStream::new(SliceStream {
            bytes: &zip_bytes,
            cursor: 0,
        });
        let mut small_container_scratch = [0u8; 3840];
        let res_small = load_container_xml_and_find_opf_path(
            &mut zip_small,
            &mut header_scratch,
            &mut name_scratch,
            &mut compressed_scratch,
            &mut small_container_scratch,
            &mut zip_inflate,
            &mut opf_path_buf,
        );
        assert_eq!(res_small, Err(EpubError::Zip(ZipError::OutputTooSmall)));

        // 2. With 4096 bytes (the fixed limit), it must succeed
        let mut zip_full = ZipLocalStream::new(SliceStream {
            bytes: &zip_bytes,
            cursor: 0,
        });
        let mut full_container_scratch = [0u8; 4096];
        let mut zip_inflate = inflate_scratch(); // reset inflation
        let res_full = load_container_xml_and_find_opf_path(
            &mut zip_full,
            &mut header_scratch,
            &mut name_scratch,
            &mut compressed_scratch,
            &mut full_container_scratch,
            &mut zip_inflate,
            &mut opf_path_buf,
        );
        assert!(res_full.is_ok());
        assert_eq!(opf_path_buf.as_str(), "OEBPS/content.opf");
    }

    /// A sink that records what the coordinate space looked like: every
    /// block's offset and the text that claimed it.
    #[derive(Default)]
    struct OffsetSink {
        blocks: std::vec::Vec<(u32, std::string::String)>,
    }

    impl XhtmlBlockSink for OffsetSink {
        fn push_block(
            &mut self,
            text: &str,
            _role: TextRole,
            _style: FontStyle,
            _align: TextAlign,
            _paragraph_end: bool,
            logical_offset: u32,
        ) -> Result<(), XhtmlError> {
            self.blocks.push((logical_offset, text.into()));
            Ok(())
        }
    }

    const ANCHOR_DOC: &str = concat!(
        "<html><body><p>The first paragraph, which runs on for a while so ",
        "that the wrap point matters.</p><p>Second.</p>",
        "<img src=\"plate.png\" alt=\"A plate\"/><p>Third and last.</p></body></html>"
    );

    #[test]
    fn every_block_starts_where_the_one_before_it_ended() {
        let mut sink = OffsetSink::default();
        xhtml_blocks_to_sink(ANCHOR_DOC, None, &mut sink).expect("parses");
        assert!(sink.blocks.len() >= 4, "{:?}", sink.blocks);
        assert_eq!(sink.blocks[0].0, 0, "the first block opens the stream");
        for pair in sink.blocks.windows(2) {
            let (offset, text) = &pair[0];
            let (next_offset, _) = &pair[1];
            assert_eq!(
                *next_offset,
                offset + crate::anchor::block_stream_len(text.len()),
                "offsets run contiguously: {:?}",
                sink.blocks
            );
        }
    }

    #[test]
    fn an_image_holds_a_place_of_its_own() {
        let mut sink = OffsetSink::default();
        xhtml_blocks_to_sink(ANCHOR_DOC, None, &mut sink).expect("parses");
        let plate = sink
            .blocks
            .iter()
            .position(|(_, text)| text.contains("A plate"))
            .expect("the image emits a block");
        assert!(plate > 0, "with a paragraph before it");
        let before = sink.blocks[plate - 1].0;
        let at = sink.blocks[plate].0;
        let after = sink.blocks[plate + 1].0;
        assert!(before < at && at < after, "and a place between them");
    }

    #[test]
    fn a_streamed_parse_lands_on_the_same_offsets() {
        // The one way this coordinate space could drift without anyone
        // noticing: firmware feeds the parser in bounded windows, and a
        // window boundary must not move a block's place in the stream.
        let mut whole = OffsetSink::default();
        xhtml_blocks_to_sink(ANCHOR_DOC, None, &mut whole).expect("parses");

        for window in [1usize, 3, 7, 64, 4096] {
            let mut streamed = OffsetSink::default();
            let mut tokenizer = StreamingXmlTokenizer::new();
            let mut parser = XhtmlBlockStreamParser::new(false);
            let bytes = ANCHOR_DOC.as_bytes();
            let mut at = 0usize;
            while at < bytes.len() {
                let end = (at + window).min(bytes.len());
                tokenizer
                    .feed_xhtml_blocks(&bytes[at..end], &mut parser, None, &mut streamed)
                    .expect("feeds");
                at = end;
            }
            tokenizer
                .finish_xhtml_blocks(&mut parser, &mut streamed)
                .expect("finishes");
            assert_eq!(
                streamed.blocks, whole.blocks,
                "a {window}-byte window changed the stream"
            );
        }
    }

    #[test]
    fn the_cursor_reports_where_the_next_block_goes() {
        let mut sink = OffsetSink::default();
        let mut parser = XhtmlBlockStreamParser::new(true);
        assert_eq!(parser.stream_offset(), 0, "a fresh spine item starts at 0");
        parser.handle_text("Some words.", &mut sink).expect("text");
        parser.finish(&mut sink).expect("finish");
        let (offset, text) = sink.blocks.last().expect("a block").clone();
        assert_eq!(
            parser.stream_offset(),
            offset + crate::anchor::block_stream_len(text.len()),
            "and ends past the block it emitted"
        );
    }

    #[test]
    fn cdata_sections_emit_verbatim_text_in_buffered_and_streaming_parsers() {
        let xhtml = "<body><p>Before <![CDATA[Write &lt;tag&gt; &amp; \"quotes\" ] and ]]]]> after</p></body>";
        let mut buffered: Vec<TextBlock<128>, 8> = Vec::new();
        xhtml_text_blocks_with_css(xhtml, None, &mut buffered).expect("buffered parse");
        assert_eq!(buffered.len(), 1);
        assert_eq!(
            buffered[0].text.as_str(),
            "Before Write &lt;tag&gt; &amp; \"quotes\" ] and ]] after"
        );

        struct CollectSink {
            out: std::string::String,
        }
        impl XhtmlBlockSink for CollectSink {
            fn push_block(
                &mut self,
                text: &str,
                _role: TextRole,
                _style: FontStyle,
                _align: TextAlign,
                _paragraph_end: bool,
                _logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                self.out.push_str(text);
                Ok(())
            }
        }
        let mut tok = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        let mut sink = CollectSink {
            out: std::string::String::new(),
        };
        for byte in xhtml.as_bytes() {
            tok.feed_xhtml_blocks(core::slice::from_ref(byte), &mut parser, None, &mut sink)
                .expect("stream byte");
        }
        tok.finish_xhtml_blocks(&mut parser, &mut sink)
            .expect("finish stream");
        assert_eq!(
            sink.out,
            "Before Write &lt;tag&gt; &amp; \"quotes\" ] and ]] after"
        );
    }

    #[test]
    fn buffered_and_streaming_extraction_parity_with_encoded_entities() {
        let xhtml = "<body><p>&amp;lt;tag&amp;gt; &amp;amp; &quot;quotes&quot; &sbquo;low&lsquo; &bdquo;double&ldquo; &lsaquo;angle&rsaquo; &alpha;&Omega; &rarr; &ne;</p></body>";
        let mut buffered: Vec<TextBlock<128>, 8> = Vec::new();
        xhtml_text_blocks_with_css(xhtml, None, &mut buffered).expect("buffered parse");
        let buffered_text: std::string::String = buffered
            .iter()
            .map(|b| b.text.as_str())
            .collect::<std::vec::Vec<_>>()
            .join(" ");

        struct CollectSink {
            out: std::string::String,
        }
        impl XhtmlBlockSink for CollectSink {
            fn push_block(
                &mut self,
                text: &str,
                _role: TextRole,
                _style: FontStyle,
                _align: TextAlign,
                _paragraph_end: bool,
                _logical_offset: u32,
            ) -> Result<(), XhtmlError> {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    if !self.out.is_empty() {
                        self.out.push(' ');
                    }
                    self.out.push_str(trimmed);
                }
                Ok(())
            }
        }

        let mut tok = StreamingXmlTokenizer::new();
        let mut parser = XhtmlBlockStreamParser::new(false);
        let mut streaming_sink = CollectSink {
            out: std::string::String::new(),
        };
        for byte in xhtml.as_bytes() {
            tok.feed_xhtml_blocks(
                core::slice::from_ref(byte),
                &mut parser,
                None,
                &mut streaming_sink,
            )
            .expect("stream feed");
        }
        tok.finish_xhtml_blocks(&mut parser, &mut streaming_sink)
            .expect("stream finish");

        assert_eq!(
            buffered_text,
            "&lt;tag&gt; &amp; \"quotes\" ‚low‘ „double“ ‹angle› αΩ → ≠"
        );
        assert_eq!(buffered_text, streaming_sink.out);
    }

    #[test]
    fn html4_named_entities_decode_to_expected_unicode_scalars() {
        let cases: &[(&str, char)] = &[
            // Quotation / Punctuation distinctions
            ("&sbquo;", '‚'),      // U+201A
            ("&bdquo;", '„'),      // U+201E
            ("&lsquo;", '‘'),      // U+2018
            ("&rsquo;", '’'),      // U+2019
            ("&ldquo;", '“'),      // U+201C
            ("&rdquo;", '”'),      // U+201D
            ("&lsaquo;", '‹'),     // U+2039
            ("&rsaquo;", '›'),     // U+203A
            ("&mdash;", '—'),      // U+2014
            ("&ndash;", '–'),      // U+2013
            ("&hellip;", '…'),     // U+2026
            ("&prime;", '′'),      // U+2032
            ("&Prime;", '″'),      // U+2033
            ("&oline;", '‾'),      // U+203E
            ("&frasl;", '⁄'),      // U+2044
            ("&euro;", '€'),       // U+20AC
            ("&trade;", '™'),      // U+2122
            ("&lrm;", '\u{200E}'), // U+200E
            ("&rlm;", '\u{200F}'), // U+200F
            // Greek
            ("&Alpha;", 'Α'),    // U+0391
            ("&Omega;", 'Ω'),    // U+03A9
            ("&alpha;", 'α'),    // U+03B1
            ("&omega;", 'ω'),    // U+03C9
            ("&thetasym;", 'ϑ'), // U+03D1
            ("&upsih;", 'ϒ'),    // U+03D2
            ("&piv;", 'ϖ'),      // U+03D6
            // Arrows
            ("&larr;", '←'),  // U+2190
            ("&rarr;", '→'),  // U+2192
            ("&uarr;", '↑'),  // U+2191
            ("&darr;", '↓'),  // U+2193
            ("&harr;", '↔'),  // U+2194
            ("&crarr;", '↵'), // U+21B5
            ("&lArr;", '⇐'),  // U+21D0
            ("&rArr;", '⇒'),  // U+21D2
            // Math
            ("&forall;", '∀'),      // U+2200
            ("&part;", '∂'),        // U+2202
            ("&exist;", '∃'),       // U+2203
            ("&empty;", '∅'),       // U+2205
            ("&nabla;", '∇'),       // U+2207
            ("&isin;", '∈'),        // U+2208
            ("&notin;", '∉'),       // U+2209
            ("&ni;", '∋'),          // U+220B
            ("&prod;", '∏'),        // U+220F
            ("&sum;", '∑'),         // U+2211
            ("&minus;", '−'),       // U+2212
            ("&lowast;", '∗'),      // U+2217
            ("&radic;", '√'),       // U+221A
            ("&prop;", '∝'),        // U+221D
            ("&infin;", '∞'),       // U+221E
            ("&ang;", '∠'),         // U+2220
            ("&and;", '∧'),         // U+2227
            ("&or;", '∨'),          // U+2228
            ("&cap;", '∩'),         // U+2229
            ("&cup;", '∪'),         // U+222A
            ("&int;", '∫'),         // U+222B
            ("&there4;", '∴'),      // U+2234
            ("&sim;", '∼'),         // U+223C
            ("&cong;", '≅'),        // U+2245
            ("&asymp;", '≈'),       // U+2248
            ("&ne;", '≠'),          // U+2260
            ("&equiv;", '≡'),       // U+2261
            ("&le;", '≤'),          // U+2264
            ("&ge;", '≥'),          // U+2265
            ("&sub;", '⊂'),         // U+2282
            ("&sup;", '⊃'),         // U+2283
            ("&nsub;", '⊄'),        // U+2284
            ("&sube;", '⊆'),        // U+2286
            ("&supe;", '⊇'),        // U+2287
            ("&oplus;", '⊕'),       // U+2295
            ("&otimes;", '⊗'),      // U+2297
            ("&perp;", '⊥'),        // U+22A5
            ("&sdot;", '⋅'),        // U+22C5
            ("&lceil;", '⌈'),       // U+2308
            ("&rceil;", '⌉'),       // U+2309
            ("&lfloor;", '⌊'),      // U+230A
            ("&rfloor;", '⌋'),      // U+230B
            ("&lang;", '\u{2329}'), // U+2329
            ("&rang;", '\u{232A}'), // U+232A
            // Suits & shapes
            ("&loz;", '◊'),    // U+25CA
            ("&spades;", '♠'), // U+2660
            ("&clubs;", '♣'),  // U+2663
            ("&hearts;", '♥'), // U+2665
            ("&diams;", '♦'),  // U+2666
        ];
        for &(entity, expected) in cases {
            assert_eq!(
                decode_html_entity(entity),
                Some(expected),
                "Failed to decode entity {entity}"
            );
        }
    }

    #[test]
    fn nbsp_and_latin_entities_decode_and_preserve_non_breaking_space() {
        let xhtml =
            "<body><p>&nbsp;— Café &eacute;t&eacute; &laquo;non&nbsp;breaking&raquo;</p></body>";
        let mut blocks: Vec<TextBlock<128>, 8> = Vec::new();
        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("parse");
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].text.as_str(),
            "\u{00A0}— Café été «non\u{00A0}breaking»"
        );
    }

    #[test]
    fn hr_and_paragraph_wrapped_list_items_render_cleanly() {
        let xhtml =
            "<body><p>Above</p><hr/><ul><li><p>First</p><p>Follow-up</p></li></ul><ol><li><p>Numbered</p></li></ol></body>";
        let mut blocks: Vec<TextBlock<128>, 8> = Vec::new();
        xhtml_text_blocks_with_css(xhtml, None, &mut blocks).expect("parse");
        let texts: std::vec::Vec<(&str, TextAlign)> =
            blocks.iter().map(|b| (b.text.as_str(), b.align)).collect();
        assert_eq!(
            texts,
            std::vec![
                ("Above", TextAlign::Justify),
                ("* * *", TextAlign::Center),
                ("- First", TextAlign::Justify),
                ("Follow-up", TextAlign::Justify),
                ("1. Numbered", TextAlign::Justify),
            ]
        );
    }
}

/// The inline-style reader checked in two layers. [`style_declarations`] is
/// checked against Servo's `cssparser`, which tokenizes and recovers from
/// errors as CSS Syntax specifies: each case builds a style from pieces of CSS
/// syntax, writes it into a `style` attribute the way XHTML must (entities and
/// all), and both readers list its `display`, `visibility` and `all`
/// declarations.
/// A disagreement shrinks to the fewest pieces that still disagree.
/// `cssparser` knows no property grammars, so the cascade on top, which values
/// are valid and which declaration wins, has tests of its own.
#[cfg(test)]
mod style_reference {
    use super::{
        attr_value, css_is_substitution, std, style_declarations, style_hides, StyleCascade,
        StyleDeclaration, StyleProperty, StyleValue, STYLE_VALUE_WORDS, STYLE_WORD_BYTES,
    };
    use cssparser::{
        AtRuleParser, CowRcStr, DeclarationParser, ParseError, Parser, ParserState,
        QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, Token,
    };
    use std::string::{String, ToString};
    use std::vec::Vec;

    enum ValueToken {
        Ident(String),
        Bang,
        Other,
    }

    /// A value's top-level tokens into `top`, when given, and whether any
    /// block in it holds a substitution function.
    fn scan_value(input: &mut Parser<'_>, mut top: Option<&mut Vec<ValueToken>>) -> bool {
        let mut substituted = false;
        // `next` passes over whitespace and comments.
        while let Ok(token) = input.next() {
            let token = token.clone();
            let nested = match &token {
                Token::Function(name) => {
                    substituted |= css_is_substitution(name);
                    true
                }
                Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                    true
                }
                _ => false,
            };
            if let Some(top) = top.as_deref_mut() {
                top.push(match &token {
                    Token::Ident(word) => ValueToken::Ident(word.to_string()),
                    Token::Delim('!') => ValueToken::Bang,
                    _ => ValueToken::Other,
                });
            }
            if nested {
                let _ = input.parse_nested_block(|block| {
                    substituted |= scan_value(block, None);
                    Ok::<(), ParseError<()>>(())
                });
            }
        }
        substituted
    }

    /// The `display`, `visibility` and `all` declarations `cssparser` finds.
    fn reference_declarations(css: &str) -> Vec<StyleDeclaration> {
        struct Declarations;
        impl<'i> DeclarationParser<'i> for Declarations {
            type Declaration = Option<StyleDeclaration>;
            type Error = ();

            fn parse_value(
                &mut self,
                name: CowRcStr<'i>,
                input: &mut Parser<'i>,
                _declaration_start: &ParserState,
            ) -> Result<Option<StyleDeclaration>, ParseError<()>> {
                let property = if name.eq_ignore_ascii_case("display") {
                    StyleProperty::Display
                } else if name.eq_ignore_ascii_case("visibility") {
                    StyleProperty::Visibility
                } else if name.eq_ignore_ascii_case("all") {
                    StyleProperty::All
                } else {
                    while input.next().is_ok() {}
                    return Ok(None);
                };
                let mut tokens = Vec::new();
                let substituted = scan_value(input, Some(&mut tokens));
                // CSS Syntax, consume a declaration: a value ending in `!`
                // and `important` loses them and is important.
                let mut important = false;
                if let [.., ValueToken::Bang, ValueToken::Ident(word)] = tokens.as_slice() {
                    if word.eq_ignore_ascii_case("important") {
                        important = true;
                        tokens.truncate(tokens.len() - 2);
                    }
                }
                let keywords = (1..=STYLE_VALUE_WORDS).contains(&tokens.len())
                    && tokens.iter().all(|token| {
                        matches!(token, ValueToken::Ident(word) if word.len() <= STYLE_WORD_BYTES)
                    });
                let value = if substituted {
                    StyleValue::Substituted
                } else if keywords {
                    let mut words = heapless::Vec::new();
                    for token in &tokens {
                        if let ValueToken::Ident(word) = token {
                            let mut lower = heapless::String::new();
                            lower.push_str(&word.to_ascii_lowercase()).unwrap();
                            words.push(lower).unwrap();
                        }
                    }
                    StyleValue::Keywords(words)
                } else {
                    StyleValue::Other
                };
                Ok(Some(StyleDeclaration {
                    property,
                    value,
                    important,
                }))
            }
        }
        impl<'i> AtRuleParser<'i> for Declarations {
            type Prelude = ();
            type AtRule = Option<StyleDeclaration>;
            type Error = ();
        }
        impl<'i> QualifiedRuleParser<'i> for Declarations {
            type Prelude = ();
            type QualifiedRule = Option<StyleDeclaration>;
            type Error = ();
        }
        // A style attribute holds declarations only; nested rules are not
        // allowed there.
        impl<'i> RuleBodyItemParser<'i, Option<StyleDeclaration>, ()> for Declarations {
            fn parse_declarations(&self) -> bool {
                true
            }
            fn parse_qualified(&self) -> bool {
                false
            }
        }

        let mut parser = Parser::new(css);
        RuleBodyParser::new(&mut parser, &mut Declarations)
            .filter_map(|item| item.ok().flatten())
            .collect()
    }

    /// The style as XHTML carries it inside `style="..."`.
    fn attribute_tag(css: &str) -> String {
        let mut tag = String::from("p style=\"");
        for ch in css.chars() {
            match ch {
                '&' => tag.push_str("&amp;"),
                '"' => tag.push_str("&quot;"),
                '<' => tag.push_str("&lt;"),
                '\n' => tag.push_str("&#10;"),
                '\r' => tag.push_str("&#13;"),
                '\t' => tag.push_str("&#9;"),
                '\u{a0}' => tag.push_str("&nbsp;"),
                _ => tag.push(ch),
            }
        }
        tag.push('"');
        tag
    }

    fn our_declarations(css: &str) -> Vec<StyleDeclaration> {
        let tag = attribute_tag(css);
        let mut found = Vec::new();
        style_declarations(attr_value(&tag, "style").unwrap(), |declaration| {
            // The reference reads these three.
            if matches!(
                declaration.property,
                StyleProperty::Display | StyleProperty::Visibility | StyleProperty::All
            ) {
                found.push(declaration)
            }
        });
        found
    }

    fn reference_hides(css: &str) -> bool {
        let mut cascade = StyleCascade::default();
        for declaration in reference_declarations(css) {
            cascade.apply(&declaration);
        }
        cascade.hides()
    }

    fn disagrees(pieces: &[&str]) -> bool {
        let css: String = pieces.concat();
        our_declarations(&css) != reference_declarations(&css)
    }

    /// The inputs that set the reader apart from a word search: URLs and
    /// escapes are tokens, and `!important` is the only priority.
    #[test]
    fn style_hides_reads_css_tokens() {
        for (css, hides) in [
            ("background:url(/*);display:none", true),
            ("display:n\\one", true),
            ("dis\\play:none", true),
            ("display:\\6e one", true),
            ("display:none !foo", false),
            ("display:none\u{a0}", false),
            ("display:\u{a0}none", false),
            ("display:none!important!important", false),
            ("x:(;display:none)", false),
            ("@x{;display:none}display:none", true),
        ] {
            assert_eq!(reference_hides(css), hides, "cssparser on {css:?}");
            assert_eq!(style_hides(&attribute_tag(css)), hides, "{css:?}");
        }
    }

    /// Each property's last valid declaration wins, an `!important` one over
    /// any other; a value CSS rejects is dropped and changes nothing.
    #[test]
    fn style_cascade_follows_the_last_valid_declaration() {
        for (css, hides) in [
            ("display:none; display:block", false),
            ("display:block; display:none", true),
            ("display:none; display:foo", true),
            ("display:none; display:none none", true),
            ("display:none; display:'block'", true),
            ("display:none; display:inline flow-root list-item", false),
            ("display:none; display:list-item flow", false),
            ("display:none; display:block inline", true),
            ("display:none; display:list-item table", true),
            ("display:none; display:list-item list-item", true),
            ("display:none; display:table-header-group", false),
            ("display:none; display:INHERIT", false),
            ("display:none; display:inherit block", true),
            ("display:none; display:var(--shown)", false),
            ("display:none; display:calc(var(--x))", false),
            ("display:none; display:calc(1)", true),
            ("display:none !important; display:block", true),
            ("display:none !important; display:block !important", false),
            ("display:block !important; display:none", false),
            ("visibility:hidden; visibility:visible", false),
            ("visibility:visible; visibility:collapse", true),
            ("visibility:hidden; visibility:shown", true),
            ("visibility:hidden; display:block", true),
            ("display:none; visibility:visible", true),
            ("display:none;", true),
            ("display:", false),
            ("display:none; all:initial", false),
            ("all:initial; display:none", true),
            ("visibility:hidden; all:unset", false),
            ("display:none; all:INHERIT", false),
            ("display:none; all:revert-layer", false),
            ("display:none; all:var(--reset)", false),
            ("display:none; all:foo", true),
            ("display:none; all:initial inherit", true),
            ("display:none !important; all:initial", true),
            ("display:none; all:initial !important; display:none", false),
        ] {
            assert_eq!(style_hides(&attribute_tag(css)), hides, "{css:?}");
        }
    }

    /// Declarations a case starts from, before mutation.
    const SEEDS: &[&[&str]] = &[
        &["display", ":", "none"],
        &["visibility", ":", "hidden"],
        &["display", " ", ":", " ", "none", " ", "!", "important"],
        &["DISPLAY", ":", "NONE", "!important"],
        &["display", ":", "block"],
        &["display", ":", "inline", " ", "flow-root"],
        &["display", ":", "var(", "--x", ")"],
        &["visibility", ":", "visible"],
        &["visibility", ":", "collapse", "!important"],
        &["all", ":", "initial"],
        &["color", ":", "red"],
        &["--x", ":", "'", "/*", "'"],
        &["width", ":", "calc(", "1", "%", ")"],
        &["background", ":", "url(", "a", ")"],
        &["@x", " ", "{", "}"],
    ];

    /// What a mutation inserts or swaps in: pieces of CSS syntax.
    const PIECES: &[&str] = &[
        "display",
        "visibility",
        "none",
        "hidden",
        "block",
        "visible",
        "inherit",
        "all",
        "unset",
        "list-item",
        "flow",
        "--x",
        "a",
        "e",
        "red",
        "url(",
        "url( ",
        "calc(",
        "var(",
        "(",
        ")",
        "[",
        "]",
        "{",
        "}",
        ":",
        ";",
        " ",
        "\n",
        "\r",
        "\t",
        "/*",
        "*/",
        "*",
        "/",
        "'",
        "\"",
        "\\",
        "\\6e ",
        "\\6E",
        "\\n",
        "\\\n",
        "!",
        "important",
        "!important",
        "@x",
        "&",
        "<",
        ",",
        "#",
        "-",
        "+",
        ".",
        "0",
        "1",
        "%",
        "\u{e9}",
        "\u{a0}",
        "\0",
    ];

    #[test]
    fn style_declarations_agree_with_cssparser() {
        // xorshift64, seeded, so a failure reproduces.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        const CASES: usize = 100_000;
        let (mut hidden, mut overridden) = (0, 0);
        for _ in 0..CASES {
            let mut pieces: Vec<&str> = Vec::new();
            for declaration in 0..1 + next(3) {
                if declaration > 0 {
                    pieces.push(";");
                }
                pieces.extend_from_slice(SEEDS[next(SEEDS.len())]);
            }
            for _ in 0..next(4) {
                let at = next(pieces.len() + 1);
                let piece = PIECES[next(PIECES.len())];
                match next(3) {
                    0 => pieces.insert(at, piece),
                    1 if at < pieces.len() => pieces[at] = piece,
                    _ if at < pieces.len() => {
                        pieces.remove(at);
                    }
                    _ => pieces.push(piece),
                }
            }
            let css: String = pieces.concat();
            hidden += usize::from(reference_hides(&css));
            overridden += usize::from(reference_declarations(&css).len() > 1);
            if !disagrees(&pieces) {
                continue;
            }
            // Drop pieces while the disagreement stands.
            let mut index = 0;
            while index < pieces.len() {
                let removed = pieces.remove(index);
                if !disagrees(&pieces) {
                    pieces.insert(index, removed);
                    index += 1;
                }
            }
            let css: String = pieces.concat();
            panic!(
                "style {css:?}:\n  ours      {:?}\n  cssparser {:?}",
                our_declarations(&css),
                reference_declarations(&css)
            );
        }
        // Both answers must be common, and so must styles where a later
        // declaration meets an earlier one, or agreement proves little.
        assert!(
            (CASES / 5..CASES * 4 / 5).contains(&hidden),
            "{hidden} of {CASES} cases hidden"
        );
        assert!(
            overridden > CASES / 10,
            "{overridden} of {CASES} cases have two declarations"
        );
    }
}
