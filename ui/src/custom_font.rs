//! RAM cache of custom-font glyph metrics and kerning, and the run
//! measurement built on it, with the font pack behind a sans-IO seam.
//!
//! The firmware owns the card; this module owns the decision of *when* the
//! card is worth touching. That decision is the whole optimization (see
//! [`for_each_metric`]), so it lives here, where a host test can count the
//! opens, rather than on the far side of `embedded_sdmmc`.

use display::font::{FontStyle, GlyphMetric, StyledChars};
use proto::font_pack::{
    font_pack_codepoint_index, font_pack_kerning_index, FontPackFaceRecord, FontPackKerningRecord,
    FONT_PACK_KERNING_BYTES, FONT_PACK_KERNING_CODEPOINTS, FONT_PACK_MAX_KERNING_PAIRS,
    FONT_PACK_METRIC_BYTES,
};

pub mod bitmap_cache;
pub use bitmap_cache::BitmapCache;

/// One metric record as it is stored in the pack, before decoding.
pub type MetricRecord = [u8; FONT_PACK_METRIC_BYTES];

/// Mixed into the pack identity that keys stored pagination
/// ([`layout_identity`]). Raise it when a custom face measures differently
/// for the same pack. When a pack is installed, cached books rebuild once on
/// next open because cache acceptance checks the pack identity. Cards without
/// a pack keep their caches (`0` stays `0`).
pub const CUSTOM_LAYOUT_REVISION: u64 = 1;

/// The identity stored pagination is keyed by for a pack: the pack's own
/// identity and [`CUSTOM_LAYOUT_REVISION`]. Zero, which means no pack,
/// stays zero.
pub const fn layout_identity(pack_identity: u64) -> u64 {
    if pack_identity == 0 {
        return 0;
    }
    let mixed = pack_identity ^ CUSTOM_LAYOUT_REVISION.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if mixed == 0 {
        // The one pack identity the mix would map onto "no pack".
        1
    } else {
        mixed
    }
}

/// Printable ASCII is the first codepoint range of the pack
/// (`font_pack_codepoint_index(0x20) == 0`), so a face's ASCII metrics are
/// one contiguous run at the start of its metric table.
const ASCII_METRIC_COUNT: usize = 95;
const ASCII_FIRST: u16 = 0x20;
const ASCII_LAST: u16 = 0x7E;
/// Regular/Italic/Bold/BoldItalic of the active size all stay resident.
#[cfg(not(feature = "device-x3"))]
const METRIC_CACHE_SLOTS: usize = 4;
/// The X3 has under 1 KiB of static RAM to spare above its stack floor, so
/// its kerning table is paid for with two of the four ASCII slots: the two
/// styles in use stay resident, and a third refills one of them.
#[cfg(feature = "device-x3")]
const METRIC_CACHE_SLOTS: usize = 2;
/// Enough to retain a multilingual paragraph's working set of non-ASCII
/// metrics without consuming the X3's tightly budgeted static RAM
/// (16 slots x ~20 B on top of the ASCII slots).
const NON_ASCII_METRIC_SLOTS: usize = 16;
/// Resident kerning tables, about 2.2 KiB each. Two hold the usual pair of
/// styles a paragraph alternates between.
#[cfg(not(feature = "device-x3"))]
const KERNING_SLOTS: usize = 2;
/// One on the X3, which has no static RAM for a second: a run that changes
/// style reads the other style's table again, up to 6 KiB from the pack.
#[cfg(feature = "device-x3")]
const KERNING_SLOTS: usize = 1;
/// One row boundary per kerning codepoint and one past the last.
const KERNING_ROWS: usize = FONT_PACK_KERNING_CODEPOINTS + 1;
/// Kerning records read per call while a table loads: 192 bytes of stack.
const KERNING_READ_RECORDS: usize = 32;
/// A pair's adjustment keeps nine signed bits, 16 pixels either way in 12.4
/// fixed point. Its other seven bits name the right glyph.
const KERNING_ADJUST_MIN: i16 = -256;
const KERNING_ADJUST_MAX: i16 = 255;

/// Reads from an already-open font pack. The only I/O the metric cache
/// performs.
pub trait PackReader {
    /// Read `records.len()` consecutive metric records starting at
    /// `offset`. Records are contiguous on the card, so an implementation
    /// seeks once for the whole run. `None` on any read failure.
    fn read_records(&mut self, offset: u32, records: &mut [MetricRecord]) -> Option<()>;

    /// Read `bytes.len()` bytes starting at `offset`, with one seek. `None`
    /// on any read failure.
    fn read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Option<()>;
}

/// The font pack as a slow source that must be opened before it can be
/// read. On the device, opening is a directory walk plus a file open on the
/// SD card, the cost the metric cache exists to avoid. An implementation
/// must touch nothing until `with_reader` is called.
pub trait PackSource {
    /// Open the pack and hand a reader to `read` exactly once, then close
    /// it. Returns `false` if the pack could not be opened, in which case
    /// `read` was never called.
    fn with_reader(&self, read: &mut dyn FnMut(&mut dyn PackReader)) -> bool;
}

/// RAM cache of the printable-ASCII metric rows and the kerning tables for
/// custom font faces.
///
/// Line measurement during a cold book build asks for a metric once per
/// character of the whole book; without this cache each ask was a directory
/// walk, a file open, a seek, and a 12-byte read. A slot fills once per
/// face from an open pack and then serves the overwhelming majority of
/// characters from RAM; non-ASCII falls through to a small ring of decoded
/// metrics. Slots are keyed by pack identity plus the face's metric-table
/// offset (unique per size and style within a pack), so a changed pack or
/// size misses and refills naturally. Kerning tables are held the same way,
/// keyed by the face's kerning offset.
pub struct MetricCache {
    slots: [MetricSlot; METRIC_CACHE_SLOTS],
    next_evict: usize,
    non_ascii: [NonAsciiMetricSlot; NON_ASCII_METRIC_SLOTS],
    next_non_ascii_evict: usize,
    kerning: [KerningTable; KERNING_SLOTS],
    next_kerning_evict: usize,
}

#[derive(Clone, Copy)]
struct MetricSlot {
    key: Option<(u64, u32)>,
    records: [MetricRecord; ASCII_METRIC_COUNT],
}

const EMPTY_METRIC_SLOT: MetricSlot = MetricSlot {
    key: None,
    records: [[0u8; FONT_PACK_METRIC_BYTES]; ASCII_METRIC_COUNT],
};

/// One decoded non-ASCII metric, keyed like the ASCII slots plus the
/// codepoint. Pages in scripts beyond ASCII hit the same few dozen
/// characters repeatedly, so even a small ring removes most per-char
/// pack reads.
#[derive(Clone, Copy)]
struct NonAsciiMetricSlot {
    key: Option<(u64, u32, u16)>,
    metric: GlyphMetric,
}

const EMPTY_GLYPH_METRIC: GlyphMetric = GlyphMetric {
    offset: 0,
    len: 0,
    width: 0,
    height: 0,
    x_offset: 0,
    y_offset: 0,
    advance_fp: 0,
};

const EMPTY_NON_ASCII_SLOT: NonAsciiMetricSlot = NonAsciiMetricSlot {
    key: None,
    metric: EMPTY_GLYPH_METRIC,
};

/// One face's kerning pairs in RAM, two bytes a pair. `rows[left]` and
/// `rows[left + 1]` bound the pairs whose left glyph has kerning index
/// `left`. A pair holds the right glyph's kerning index in its top seven
/// bits and the adjustment in its low nine.
#[derive(Clone, Copy)]
struct KerningTable {
    identity: u64,
    offset: u32,
    filled: bool,
    rows: [u16; KERNING_ROWS],
    pairs: [u16; FONT_PACK_MAX_KERNING_PAIRS],
}

const EMPTY_KERNING_TABLE: KerningTable = KerningTable {
    identity: 0,
    offset: 0,
    filled: false,
    rows: [0; KERNING_ROWS],
    pairs: [0; FONT_PACK_MAX_KERNING_PAIRS],
};

impl KerningTable {
    fn holds(&self, identity: u64, face: FontPackFaceRecord) -> bool {
        self.filled && self.identity == identity && self.offset == face.kerning_offset
    }

    fn adjust_fp(&self, left: u8, right: u8) -> i32 {
        let left = usize::from(left);
        let bounds = self.rows.get(left).zip(self.rows.get(left + 1));
        let Some(row) =
            bounds.and_then(|(start, end)| self.pairs.get(usize::from(*start)..usize::from(*end)))
        else {
            return 0;
        };
        match row.binary_search_by_key(&u16::from(right), |pair| pair >> 9) {
            // The low nine bits, sign extended.
            Ok(at) => i32::from(((row[at] << 7) as i16) >> 7),
            Err(_) => 0,
        }
    }

    /// Read the face's pairs from an open pack. A pair naming a glyph
    /// outside the kerning set is skipped, and a list that stops rising by
    /// left glyph ends there, so the same bytes always give the same table.
    fn load(
        &mut self,
        reader: &mut dyn PackReader,
        identity: u64,
        face: FontPackFaceRecord,
    ) -> Option<()> {
        self.filled = false;
        let count = (face.kerning_count as usize).min(FONT_PACK_MAX_KERNING_PAIRS);
        let mut chunk = [0u8; KERNING_READ_RECORDS * FONT_PACK_KERNING_BYTES];
        let mut stored = 0usize;
        let mut row = 0usize;
        let mut read = 0usize;
        self.rows[0] = 0;
        'records: while read < count {
            let take = (count - read).min(KERNING_READ_RECORDS);
            let bytes = &mut chunk[..take * FONT_PACK_KERNING_BYTES];
            let offset = face
                .kerning_offset
                .checked_add((read * FONT_PACK_KERNING_BYTES) as u32)?;
            reader.read_bytes(offset, bytes)?;
            for record in bytes.as_chunks::<FONT_PACK_KERNING_BYTES>().0 {
                let record = FontPackKerningRecord::decode(record);
                let (Some(left), Some(right)) = (
                    font_pack_kerning_index(record.left),
                    font_pack_kerning_index(record.right),
                ) else {
                    continue;
                };
                let left = usize::from(left);
                if left < row {
                    break 'records;
                }
                while row < left {
                    row += 1;
                    self.rows[row] = stored as u16;
                }
                let adjust = record
                    .adjust_fp
                    .clamp(KERNING_ADJUST_MIN, KERNING_ADJUST_MAX);
                self.pairs[stored] = (u16::from(right) << 9) | (adjust as u16 & 0x1FF);
                stored += 1;
            }
            read += take;
        }
        while row < FONT_PACK_KERNING_CODEPOINTS {
            row += 1;
            self.rows[row] = stored as u16;
        }
        self.identity = identity;
        self.offset = face.kerning_offset;
        self.filled = true;
        Some(())
    }
}

/// Both glyphs' kerning indexes, when the face kerns and both glyphs can.
fn kerning_pair(face: FontPackFaceRecord, left: u16, right: u16) -> Option<(u8, u8)> {
    if face.kerning_count == 0 {
        return None;
    }
    Some((
        font_pack_kerning_index(left)?,
        font_pack_kerning_index(right)?,
    ))
}

/// The codepoint a face draws for `ch`: its own (including superscript
/// digits, which fall back to the built-in raised digit rather than `?`),
/// or `?` for a character the pack does not carry. Kerning pairs are
/// looked up by what is drawn.
pub fn drawn_codepoint(face: FontPackFaceRecord, ch: char) -> u16 {
    let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
    if display::font::superscript_digit_value(codepoint).is_some() {
        return codepoint;
    }
    match font_pack_codepoint_index(codepoint) {
        Some(index) if index < face.metric_count as usize => codepoint,
        _ => b'?' as u16,
    }
}

impl MetricCache {
    pub const fn new() -> Self {
        Self {
            slots: [EMPTY_METRIC_SLOT; METRIC_CACHE_SLOTS],
            next_evict: 0,
            non_ascii: [EMPTY_NON_ASCII_SLOT; NON_ASCII_METRIC_SLOTS],
            next_non_ascii_evict: 0,
            kerning: [EMPTY_KERNING_TABLE; KERNING_SLOTS],
            next_kerning_evict: 0,
        }
    }

    fn ascii_index(ch: char) -> Option<usize> {
        let code = ch as u32;
        (code >= ASCII_FIRST as u32 && code <= ASCII_LAST as u32)
            .then(|| (code - ASCII_FIRST as u32) as usize)
    }

    /// Serve a cached metric without touching the card. `None` means the
    /// caller must open the pack: uncached non-ASCII char or unfilled face.
    pub fn lookup(&self, identity: u64, face: FontPackFaceRecord, ch: char) -> Option<GlyphMetric> {
        if Self::ascii_index(ch).is_none() {
            let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
            return self
                .non_ascii
                .iter()
                .find(|slot| slot.key == Some((identity, face.metrics_offset, codepoint)))
                .map(|slot| slot.metric);
        }
        let index = Self::ascii_index(ch)?;
        let key = (identity, face.metrics_offset);
        self.slots
            .iter()
            .find(|slot| slot.key == Some(key))
            .map(|slot| decode_metric(&slot.records[index]))
    }

    /// Fill the face's slot from an open pack (one sequential sweep of its
    /// ASCII run), then serve the char. Non-ASCII and packs without the
    /// full ASCII range fall back to the per-char read.
    pub fn fill_and_lookup(
        &mut self,
        reader: &mut dyn PackReader,
        identity: u64,
        face: FontPackFaceRecord,
        ch: char,
    ) -> MetricLookup {
        let Some(index) = Self::ascii_index(ch) else {
            let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
            let key = (identity, face.metrics_offset, codepoint);
            if let Some(slot) = self.non_ascii.iter().find(|slot| slot.key == Some(key)) {
                return MetricLookup::Found(slot.metric);
            }
            let metric = match metric_for_char(reader, face, ch) {
                MetricLookup::Found(metric) => metric,
                other => return other,
            };
            let slot_index = self
                .non_ascii
                .iter()
                .position(|slot| slot.key.is_none())
                .unwrap_or_else(|| {
                    let evict = self.next_non_ascii_evict;
                    self.next_non_ascii_evict =
                        (self.next_non_ascii_evict + 1) % NON_ASCII_METRIC_SLOTS;
                    evict
                });
            self.non_ascii[slot_index] = NonAsciiMetricSlot {
                key: Some(key),
                metric,
            };
            return MetricLookup::Found(metric);
        };
        let key = (identity, face.metrics_offset);
        if let Some(slot) = self.slots.iter().find(|slot| slot.key == Some(key)) {
            return MetricLookup::Found(decode_metric(&slot.records[index]));
        }
        if (face.metric_count as usize) < ASCII_METRIC_COUNT {
            return metric_for_char(reader, face, ch);
        }
        let slot_index = self
            .slots
            .iter()
            .position(|slot| slot.key.is_none())
            .unwrap_or_else(|| {
                let evict = self.next_evict;
                self.next_evict = (self.next_evict + 1) % METRIC_CACHE_SLOTS;
                evict
            });
        let slot = &mut self.slots[slot_index];
        slot.key = None;
        if reader
            .read_records(face.metrics_offset, &mut slot.records)
            .is_none()
        {
            return MetricLookup::IoError;
        }
        slot.key = Some(key);
        MetricLookup::Found(decode_metric(&slot.records[index]))
    }

    /// The kerning between two drawn glyphs of a face, in 12.4 fixed-point
    /// pixels, without touching the card. `None` means the face's table is
    /// not resident and the caller must open the pack. A pair that cannot
    /// kern is zero whether or not the table is resident.
    pub fn kerning(
        &self,
        identity: u64,
        face: FontPackFaceRecord,
        left: u16,
        right: u16,
    ) -> Option<i32> {
        let Some((left, right)) = kerning_pair(face, left, right) else {
            return Some(0);
        };
        self.kerning
            .iter()
            .find(|table| table.holds(identity, face))
            .map(|table| table.adjust_fp(left, right))
    }

    /// As [`Self::kerning`], reading the face's table from an open pack
    /// when it is not resident. `None` only when that read fails, which
    /// leaves no table behind, so the next ask reads again.
    pub fn load_and_kern(
        &mut self,
        reader: &mut dyn PackReader,
        identity: u64,
        face: FontPackFaceRecord,
        left: u16,
        right: u16,
    ) -> Option<i32> {
        let Some((left, right)) = kerning_pair(face, left, right) else {
            return Some(0);
        };
        if let Some(table) = self
            .kerning
            .iter()
            .find(|table| table.holds(identity, face))
        {
            return Some(table.adjust_fp(left, right));
        }
        let slot_index = self
            .kerning
            .iter()
            .position(|table| !table.filled)
            .unwrap_or_else(|| {
                let evict = self.next_kerning_evict;
                // Not a modulo: with one slot the count is 1.
                self.next_kerning_evict = if evict + 1 < KERNING_SLOTS {
                    evict + 1
                } else {
                    0
                };
                evict
            });
        let table = &mut self.kerning[slot_index];
        table.load(reader, identity, face)?;
        Some(table.adjust_fp(left, right))
    }
}

impl Default for MetricCache {
    fn default() -> Self {
        Self::new()
    }
}

/// How a run may reach the pack for what the cache does not hold.
enum Access<'r> {
    /// Not at all yet: a miss stops the run so the pack can be opened.
    Cache,
    /// Through the open pack.
    Pack(&'r mut dyn PackReader),
    /// The pack would not open: the cache alone, and a miss is a glyph
    /// without a metric or a pair without kerning.
    Unopenable,
}

/// One glyph of a run, as [`for_each_metric`] hands it to its visitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunGlyph {
    /// The kerning between this glyph and the one before, in 12.4
    /// fixed-point pixels: what to add to the pen before the glyph.
    pub kern_fp: i32,
    /// The codepoint drawn, which is what the next glyph kerns against:
    /// the character's own, or `?` when the face cannot draw it.
    pub drawn: u16,
    /// `None` when the face has no metric for the character, in which case
    /// nothing kerns into it.
    pub metric: Option<GlyphMetric>,
}

impl RunGlyph {
    /// A character no face can draw.
    const MISSING: Self = Self {
        kern_fp: 0,
        drawn: b'?' as u16,
        metric: None,
    };
}

/// Resolve one character. `None` only under [`Access::Cache`], when the
/// cache cannot answer and the pack must be opened. Sets `pack_ok` to
/// `false` if the pack could not be opened on a cache miss, a metric read
/// failed, or a nonresident kerning table could not be read.
fn resolve(
    cache: &mut MetricCache,
    access: &mut Access<'_>,
    identity: u64,
    face: Option<FontPackFaceRecord>,
    ch: char,
    previous: Option<u16>,
    pack_ok: &mut bool,
) -> Option<RunGlyph> {
    let Some(face) = face else {
        // The pack has no face for this style; opening it cannot help.
        return Some(RunGlyph::MISSING);
    };
    let metric = match access {
        Access::Cache => Some(cache.lookup(identity, face, ch)?),
        Access::Pack(reader) => match cache.fill_and_lookup(&mut **reader, identity, face, ch) {
            MetricLookup::Found(metric) => Some(metric),
            MetricLookup::Missing => None,
            MetricLookup::IoError => {
                *pack_ok = false;
                None
            }
        },
        Access::Unopenable => match cache.lookup(identity, face, ch) {
            Some(metric) => Some(metric),
            None => {
                *pack_ok = false;
                None
            }
        },
    };
    let Some(metric) = metric else {
        return Some(RunGlyph::MISSING);
    };
    let drawn = drawn_codepoint(face, ch);
    let kern_fp = match previous {
        None => 0,
        Some(left) => match access {
            Access::Cache => cache.kerning(identity, face, left, drawn)?,
            Access::Pack(reader) => {
                match cache.load_and_kern(&mut **reader, identity, face, left, drawn) {
                    Some(adjust) => adjust,
                    None => {
                        *pack_ok = false;
                        0
                    }
                }
            }
            Access::Unopenable => match cache.kerning(identity, face, left, drawn) {
                Some(adjust) => adjust,
                None => {
                    *pack_ok = false;
                    0
                }
            },
        },
    };
    Some(RunGlyph {
        kern_fp,
        drawn,
        metric: Some(metric),
    })
}

/// Measure a whole styled text run, opening the font pack only if the run
/// actually needs it. Returns `false` when the pack could not be opened on
/// a cache miss, a metric read failed, or a nonresident kerning table could
/// not be read (affected glyphs fall back to missing and affected pairs to
/// zero adjustment).
///
/// `visit` takes each character's style and its [`RunGlyph`]. `previous` is
/// the glyph the run's first character kerns against and comes back as the
/// run's last, so a line measured in several calls kerns across them. Any
/// style marker ends the pair, as it does for the built-in faces, and a
/// glyph without a metric counts as `?`.
///
/// Every character is offered to `cache` first, so a run that is entirely
/// warm (the common case once a face's ASCII range and kerning table are
/// resident, and the case pagination hits over and over as it feeds short
/// XHTML chunks through here) never opens anything.
/// [`PackSource::with_reader`] is called lazily at the first character the
/// cache cannot answer, and the rest of the run then reuses that one open
/// pack instead of paying an open/seek/close cycle per miss.
///
/// A pack that will not open degrades to the cache alone rather than
/// discarding metrics already in RAM: a transient SD failure must not
/// change line widths and repaginate the book. Kerning the cache does not
/// hold is then zero, and the return value reports `false` so callers do
/// not certify degraded pagination for reuse.
// One argument over the limit: the caller owns the pair state because it
// outlives the call.
#[expect(clippy::too_many_arguments)] // Pack source, cache, identity, face lookup, text run, previous glyph, and visitor.
pub fn for_each_metric(
    pack: &impl PackSource,
    cache: &mut MetricCache,
    identity: u64,
    face_for: impl Fn(FontStyle) -> Option<FontPackFaceRecord>,
    text: &str,
    default_style: FontStyle,
    previous: &mut Option<u16>,
    mut visit: impl FnMut(FontStyle, RunGlyph),
) -> bool {
    let mut chars = StyledChars::new(text, default_style);
    let mut missed = None;
    let mut kerning_ok = true;
    while let Some((style, ch)) = chars.next() {
        if chars.took_marker() {
            *previous = None;
        }
        let face = face_for(style);
        match resolve(
            cache,
            &mut Access::Cache,
            identity,
            face,
            ch,
            *previous,
            &mut kerning_ok,
        ) {
            Some(glyph) => emit(style, glyph, previous, &mut visit),
            None => {
                missed = Some((style, ch));
                break;
            }
        }
    }
    if chars.took_marker() {
        *previous = None;
    }
    let Some(first) = missed else {
        return kerning_ok;
    };
    let opened = pack.with_reader(&mut |reader| {
        let mut access = Access::Pack(reader);
        finish_run(
            first,
            &mut chars,
            previous,
            &mut visit,
            |style, ch, left| {
                resolve(
                    cache,
                    &mut access,
                    identity,
                    face_for(style),
                    ch,
                    left,
                    &mut kerning_ok,
                )
            },
        );
    });
    if opened {
        return kerning_ok;
    }
    let mut access = Access::Unopenable;
    finish_run(
        first,
        &mut chars,
        previous,
        &mut visit,
        |style, ch, left| {
            resolve(
                cache,
                &mut access,
                identity,
                face_for(style),
                ch,
                left,
                &mut kerning_ok,
            )
        },
    );
    kerning_ok
}

/// The kerning between two drawn glyphs of a face, for a join measured
/// outside a run: from RAM when the face's table is resident, otherwise
/// through one open of the pack. Returns `Some(0)` when there is no face or
/// the pair cannot kern, and `None` when a nonresident table could not be
/// opened or read.
pub fn kerning(
    pack: &impl PackSource,
    cache: &mut MetricCache,
    identity: u64,
    face: Option<FontPackFaceRecord>,
    left: u16,
    right: u16,
) -> Option<i32> {
    let Some(face) = face else {
        return Some(0);
    };
    if let Some(kern_fp) = cache.kerning(identity, face, left, right) {
        return Some(kern_fp);
    }
    let mut kern_fp = None;
    pack.with_reader(&mut |reader| {
        kern_fp = cache.load_and_kern(reader, identity, face, left, right);
    });
    kern_fp
}

/// Hand one resolved glyph to the visitor and make it the next one's left.
fn emit(
    style: FontStyle,
    glyph: RunGlyph,
    previous: &mut Option<u16>,
    visit: &mut impl FnMut(FontStyle, RunGlyph),
) {
    visit(style, glyph);
    *previous = Some(glyph.drawn);
}

/// Walk a run whose first character has already been taken off the cursor,
/// resolving that character and every remaining one through `resolve`.
fn finish_run(
    first: (FontStyle, char),
    chars: &mut StyledChars<'_>,
    previous: &mut Option<u16>,
    visit: &mut impl FnMut(FontStyle, RunGlyph),
    mut resolve: impl FnMut(FontStyle, char, Option<u16>) -> Option<RunGlyph>,
) {
    let mut next = Some(first);
    while let Some((style, ch)) = next {
        // Past the cache-only pass every character resolves.
        let glyph = resolve(style, ch, *previous).unwrap_or(RunGlyph::MISSING);
        emit(style, glyph, previous, visit);
        next = chars.next();
        if chars.took_marker() {
            *previous = None;
        }
    }
}

/// The `offset` of a metric that is not the pack's: the built-in raised
/// digit that stands in for a superscript digit the pack lacks. No pack
/// glyph sits there, so drawing takes [`display::font::raised_digit`].
pub const RAISED_DIGIT_OFFSET: u32 = u32::MAX;

/// Result of looking up one glyph metric from an open pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricLookup {
    Found(GlyphMetric),
    Missing,
    IoError,
}

/// Read one character's metric from the pack, falling back to the raised
/// digit for a superscript digit the pack does not carry, and to `?` for
/// any other character it lacks. A transient read failure aborts without
/// caching a fallback glyph.
fn metric_for_char(
    reader: &mut dyn PackReader,
    face: FontPackFaceRecord,
    ch: char,
) -> MetricLookup {
    let codepoint = if ch as u32 > u16::MAX as u32 {
        b'?' as u16
    } else {
        ch as u16
    };
    match metric(reader, face, codepoint) {
        MetricLookup::Found(found) => MetricLookup::Found(found),
        MetricLookup::IoError => MetricLookup::IoError,
        MetricLookup::Missing => {
            if let Some((raised, _)) = display::font::raised_digit(codepoint, face.baseline) {
                return MetricLookup::Found(GlyphMetric {
                    offset: RAISED_DIGIT_OFFSET,
                    ..raised
                });
            }
            metric(reader, face, b'?' as u16)
        }
    }
}

fn metric(reader: &mut dyn PackReader, face: FontPackFaceRecord, codepoint: u16) -> MetricLookup {
    let Some(index) = font_pack_codepoint_index(codepoint) else {
        return MetricLookup::Missing;
    };
    if index >= face.metric_count as usize {
        return MetricLookup::Missing;
    }
    let Some(offset) = face
        .metrics_offset
        .checked_add((index * FONT_PACK_METRIC_BYTES) as u32)
    else {
        return MetricLookup::Missing;
    };
    let mut bytes = [0u8; FONT_PACK_METRIC_BYTES];
    if reader
        .read_records(offset, core::slice::from_mut(&mut bytes))
        .is_none()
    {
        return MetricLookup::IoError;
    }
    let metric = decode_metric(&bytes);
    // A fixed superscript slot may be empty even in a full metric table.
    if metric.len == 0 && display::font::superscript_digit_value(codepoint).is_some() {
        return MetricLookup::Missing;
    }
    MetricLookup::Found(metric)
}

pub fn decode_metric(bytes: &MetricRecord) -> GlyphMetric {
    GlyphMetric {
        offset: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        len: u16::from_le_bytes([bytes[4], bytes[5]]),
        width: bytes[6],
        height: bytes[7],
        x_offset: bytes[8] as i8,
        y_offset: bytes[9] as i8,
        advance_fp: u16::from_le_bytes([bytes[10], bytes[11]]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use display::font::{style_marker_code, STYLE_MARKER};
    use proto::font_pack::FONT_PACK_CODEPOINT_COUNT;

    const IDENTITY: u64 = 0x0123_4567_89ab_cdef;
    const METRICS_OFFSET: u32 = 64;

    fn encode_metric(metric: &GlyphMetric) -> MetricRecord {
        let mut out = [0u8; FONT_PACK_METRIC_BYTES];
        out[..4].copy_from_slice(&metric.offset.to_le_bytes());
        out[4..6].copy_from_slice(&metric.len.to_le_bytes());
        out[6] = metric.width;
        out[7] = metric.height;
        out[8] = metric.x_offset as u8;
        out[9] = metric.y_offset as u8;
        out[10..].copy_from_slice(&metric.advance_fp.to_le_bytes());
        out
    }

    /// The metric a face carries for `ch`, derived from the codepoint index
    /// so every record in the table is distinguishable.
    fn expected_metric(face: FontPackFaceRecord, ch: char) -> GlyphMetric {
        let index = font_pack_codepoint_index(ch as u16).expect("char is in the pack") as u16;
        GlyphMetric {
            offset: u32::from(index),
            len: index,
            width: (index % 251) as u8,
            height: 16,
            x_offset: 1,
            y_offset: -2,
            advance_fp: index.wrapping_add(u16::from(face.style)) | 1,
        }
    }

    fn face(style: u8, metrics_offset: u32) -> FontPackFaceRecord {
        FontPackFaceRecord {
            size_px: 22,
            style,
            line_height: 28,
            baseline: 22,
            flags: 0,
            metrics_offset,
            metric_count: u32::from(FONT_PACK_CODEPOINT_COUNT),
            bitmap_offset: 0,
            bitmap_len: 0,
            kerning_offset: 0,
            kerning_count: 0,
        }
    }

    /// A font pack held in memory that counts what a card would charge for:
    /// every `with_reader` is a directory walk plus a file open on the SD.
    struct FakePack {
        bytes: Vec<u8>,
        opens: Cell<usize>,
        record_reads: Cell<usize>,
        /// Byte reads, which only a kerning table load makes.
        kerning_reads: Cell<usize>,
        openable: Cell<bool>,
        kerning_readable: Cell<bool>,
    }

    impl FakePack {
        /// Build a pack carrying a full metric table for each of `faces`.
        fn with_faces(faces: &[FontPackFaceRecord]) -> Self {
            let table_bytes = FONT_PACK_CODEPOINT_COUNT as usize * FONT_PACK_METRIC_BYTES;
            let end = faces
                .iter()
                .map(|face| face.metrics_offset as usize + table_bytes)
                .max()
                .unwrap_or(0);
            let mut bytes = vec![0u8; end];
            for face in faces {
                for index in 0..FONT_PACK_CODEPOINT_COUNT {
                    let metric = GlyphMetric {
                        offset: u32::from(index),
                        len: index,
                        width: (index % 251) as u8,
                        height: 16,
                        x_offset: 1,
                        y_offset: -2,
                        advance_fp: index.wrapping_add(u16::from(face.style)) | 1,
                    };
                    let at = face.metrics_offset as usize + index as usize * FONT_PACK_METRIC_BYTES;
                    bytes[at..at + FONT_PACK_METRIC_BYTES].copy_from_slice(&encode_metric(&metric));
                }
            }
            Self {
                bytes,
                opens: Cell::new(0),
                record_reads: Cell::new(0),
                kerning_reads: Cell::new(0),
                openable: Cell::new(true),
                kerning_readable: Cell::new(true),
            }
        }

        /// Store `pairs` as the face's kerning records, where its record
        /// says they are.
        fn with_kerning(mut self, face: FontPackFaceRecord, pairs: &[(u16, u16, i16)]) -> Self {
            assert_eq!(face.kerning_count as usize, pairs.len());
            let at = face.kerning_offset as usize;
            let end = at + pairs.len() * FONT_PACK_KERNING_BYTES;
            if self.bytes.len() < end {
                self.bytes.resize(end, 0);
            }
            for (index, (left, right, adjust)) in pairs.iter().enumerate() {
                let record = &mut self.bytes[at + index * FONT_PACK_KERNING_BYTES..][..6];
                record[..2].copy_from_slice(&left.to_le_bytes());
                record[2..4].copy_from_slice(&right.to_le_bytes());
                record[4..].copy_from_slice(&adjust.to_le_bytes());
            }
            self
        }
    }

    struct FakeReader<'a>(&'a FakePack);

    impl PackReader for FakeReader<'_> {
        fn read_records(&mut self, offset: u32, records: &mut [MetricRecord]) -> Option<()> {
            self.0
                .record_reads
                .set(self.0.record_reads.get() + records.len());
            let mut at = offset as usize;
            for record in records.iter_mut() {
                let end = at.checked_add(FONT_PACK_METRIC_BYTES)?;
                record.copy_from_slice(self.0.bytes.get(at..end)?);
                at = end;
            }
            Some(())
        }

        fn read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Option<()> {
            if !self.0.kerning_readable.get() {
                return None;
            }
            self.0.kerning_reads.set(self.0.kerning_reads.get() + 1);
            let at = offset as usize;
            bytes.copy_from_slice(self.0.bytes.get(at..at.checked_add(bytes.len())?)?);
            Some(())
        }
    }

    impl PackSource for FakePack {
        fn with_reader(&self, read: &mut dyn FnMut(&mut dyn PackReader)) -> bool {
            if !self.openable.get() {
                return false;
            }
            self.opens.set(self.opens.get() + 1);
            read(&mut FakeReader(self));
            true
        }
    }

    /// Measure a run against one face, collecting what the visitor saw.
    fn measure(
        pack: &FakePack,
        cache: &mut MetricCache,
        only: FontPackFaceRecord,
        text: &str,
    ) -> Vec<Option<GlyphMetric>> {
        let mut seen = Vec::new();
        for_each_metric(
            pack,
            cache,
            IDENTITY,
            |_| Some(only),
            text,
            FontStyle::Regular,
            &mut None,
            |_, glyph| seen.push(glyph.metric),
        );
        seen
    }

    fn styled(parts: &[(&str, FontStyle)]) -> String {
        let mut out = String::new();
        for (text, style) in parts {
            out.push(STYLE_MARKER);
            out.push(style_marker_code(*style));
            out.push_str(text);
        }
        out
    }

    #[test]
    fn only_empty_superscript_slots_use_the_raised_digit() {
        let regular = face(0, METRICS_OFFSET);
        let mut pack = FakePack::with_faces(&[regular]);
        for ch in ['¹', '²', '³'] {
            let index = font_pack_codepoint_index(ch as u16).unwrap();
            let MetricLookup::Found(native) = metric_for_char(&mut FakeReader(&pack), regular, ch)
            else {
                panic!("expected native metric for {ch}");
            };
            assert_eq!(native.offset, index as u32);
            let at = METRICS_OFFSET as usize + index * FONT_PACK_METRIC_BYTES;
            pack.bytes[at..at + FONT_PACK_METRIC_BYTES].fill(0);
            let MetricLookup::Found(raised) = metric_for_char(&mut FakeReader(&pack), regular, ch)
            else {
                panic!("expected raised digit fallback for {ch}");
            };
            assert_eq!(raised.offset, RAISED_DIGIT_OFFSET);
            assert!(raised.len > 0);
        }
    }

    /// The regression this whole path exists for: once a face's ASCII range
    /// is warm, measuring further ASCII runs must not open the pack at all.
    /// Pagination sends many short XHTML chunks through `for_each_metric`,
    /// so an open per call would be more SD traffic than the per-char path
    /// this replaced.
    #[test]
    fn a_warm_ascii_face_is_measured_without_opening_the_pack() {
        let regular = face(0, METRICS_OFFSET);
        let pack = FakePack::with_faces(&[regular]);
        let mut cache = MetricCache::new();

        measure(&pack, &mut cache, regular, "Hello");
        assert_eq!(pack.opens.get(), 1, "the cold run fills the face");
        let reads_after_warmup = pack.record_reads.get();

        let seen = measure(&pack, &mut cache, regular, "the rest of the chapter, warm");
        assert_eq!(pack.opens.get(), 1, "a warm run must not open the pack");
        assert_eq!(
            pack.record_reads.get(),
            reads_after_warmup,
            "a warm run must not read from the pack"
        );
        assert_eq!(
            seen,
            "the rest of the chapter, warm"
                .chars()
                .map(|ch| Some(expected_metric(regular, ch)))
                .collect::<Vec<_>>()
        );
    }

    /// A cold run pays one open for the whole run, not one per miss.
    #[test]
    fn a_cold_run_opens_the_pack_exactly_once() {
        let regular = face(0, METRICS_OFFSET);
        let pack = FakePack::with_faces(&[regular]);
        let mut cache = MetricCache::new();

        let seen = measure(&pack, &mut cache, regular, "cold, and full of misses");

        assert_eq!(pack.opens.get(), 1);
        assert_eq!(seen.len(), "cold, and full of misses".chars().count());
        assert!(seen.iter().all(Option::is_some));
    }

    /// A run that switches faces mid-way still opens the pack once: the
    /// style marker's face fills through the handle the first miss opened,
    /// not through a second open.
    #[test]
    fn a_run_that_misses_two_faces_still_opens_once() {
        let table = FONT_PACK_CODEPOINT_COUNT as usize * FONT_PACK_METRIC_BYTES;
        let regular = face(0, METRICS_OFFSET);
        let italic = face(1, METRICS_OFFSET + table as u32);
        let pack = FakePack::with_faces(&[regular, italic]);
        let mut cache = MetricCache::new();
        let text = styled(&[
            ("plain ", FontStyle::Regular),
            ("leaning", FontStyle::Italic),
        ]);

        let mut seen = Vec::new();
        for_each_metric(
            &pack,
            &mut cache,
            IDENTITY,
            |style| match style {
                FontStyle::Italic => Some(italic),
                _ => Some(regular),
            },
            &text,
            FontStyle::Regular,
            &mut None,
            |style, glyph| seen.push((style, glyph.metric)),
        );

        assert_eq!(
            pack.opens.get(),
            1,
            "the italic face fills through the handle the regular miss opened"
        );
        assert_eq!(
            seen.first(),
            Some(&(FontStyle::Regular, Some(expected_metric(regular, 'p'))))
        );
        assert_eq!(
            seen.last(),
            Some(&(FontStyle::Italic, Some(expected_metric(italic, 'g'))))
        );

        let before = pack.opens.get();
        for_each_metric(
            &pack,
            &mut cache,
            IDENTITY,
            |style| match style {
                FontStyle::Italic => Some(italic),
                _ => Some(regular),
            },
            &text,
            FontStyle::Regular,
            &mut None,
            |_, _| {},
        );
        assert_eq!(pack.opens.get(), before, "both faces are warm now");
    }

    /// Non-ASCII characters miss the ASCII slots, so they are served by the
    /// ring instead; the second sighting of one must not reopen the pack.
    #[test]
    fn a_repeated_non_ascii_char_is_served_from_the_ring() {
        let regular = face(0, METRICS_OFFSET);
        let pack = FakePack::with_faces(&[regular]);
        let mut cache = MetricCache::new();

        let first = measure(&pack, &mut cache, regular, "café");
        assert_eq!(pack.opens.get(), 1);

        let second = measure(&pack, &mut cache, regular, "café");
        assert_eq!(pack.opens.get(), 1, "the ring holds the accented char");
        assert_eq!(first, second);
        assert_eq!(
            second.last(),
            Some(&Some(expected_metric(regular, 'é'))),
            "the ring must serve the same metric the pack held"
        );
    }

    /// A pack that will not open must not wipe out metrics already in RAM:
    /// falling back to a default advance for cached characters would change
    /// line widths and repaginate the book over a transient SD failure.
    #[test]
    fn an_unopenable_pack_still_serves_cached_metrics() {
        let regular = face(0, METRICS_OFFSET);
        let pack = FakePack::with_faces(&[regular]);
        let mut cache = MetricCache::new();

        measure(&pack, &mut cache, regular, "warm");
        pack.openable.set(false);
        let opens = pack.opens.get();

        let seen = measure(&pack, &mut cache, regular, "ab\u{2014}c");

        assert_eq!(
            pack.opens.get(),
            opens,
            "the failed open must not count as one"
        );
        assert_eq!(
            seen,
            [
                Some(expected_metric(regular, 'a')),
                Some(expected_metric(regular, 'b')),
                // Never read, and unreachable now: the caller's fallback
                // advance applies to this one character only.
                None,
                Some(expected_metric(regular, 'c')),
            ]
        );
    }

    /// A style with no face in the pack is answered without an open: no
    /// amount of card access would produce a metric for it.
    #[test]
    fn a_style_without_a_face_never_opens_the_pack() {
        let regular = face(0, METRICS_OFFSET);
        let pack = FakePack::with_faces(&[regular]);
        let mut cache = MetricCache::new();
        let mut seen = Vec::new();

        for_each_metric(
            &pack,
            &mut cache,
            IDENTITY,
            |_| None,
            "no face for this",
            FontStyle::Regular,
            &mut None,
            |_, glyph| seen.push(glyph.metric),
        );

        assert_eq!(pack.opens.get(), 0);
        assert!(seen.iter().all(Option::is_none));
        assert_eq!(seen.len(), "no face for this".chars().count());
    }

    /// A different pack (or a different size, which moves the face's metric
    /// table) must not be answered out of the previous pack's slots.
    #[test]
    fn a_changed_pack_identity_refills() {
        let regular = face(0, METRICS_OFFSET);
        let pack = FakePack::with_faces(&[regular]);
        let mut cache = MetricCache::new();

        measure(&pack, &mut cache, regular, "warm");
        assert_eq!(pack.opens.get(), 1);

        let mut seen = Vec::new();
        for_each_metric(
            &pack,
            &mut cache,
            IDENTITY ^ 1,
            |_| Some(regular),
            "warm",
            FontStyle::Regular,
            &mut None,
            |_, glyph| seen.push(glyph.metric),
        );

        assert_eq!(pack.opens.get(), 2, "a new pack identity must refill");
        assert!(seen.iter().all(Option::is_some));
    }

    #[test]
    fn transient_read_failure_does_not_cache_raised_digit_for_present_superscript() {
        struct FlakyReader<'a> {
            pack: &'a FakePack,
            fail: Cell<bool>,
        }
        impl PackReader for FlakyReader<'_> {
            fn read_records(&mut self, offset: u32, records: &mut [MetricRecord]) -> Option<()> {
                if self.fail.get() {
                    return None;
                }
                FakeReader(self.pack).read_records(offset, records)
            }

            fn read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Option<()> {
                if self.fail.get() {
                    return None;
                }
                FakeReader(self.pack).read_bytes(offset, bytes)
            }
        }

        let regular = face(0, METRICS_OFFSET);
        let native = expected_metric(regular, '\u{00B9}');
        let pack = FakePack::with_faces(&[regular]);
        let mut cache = MetricCache::new();
        let mut reader = FlakyReader {
            pack: &pack,
            fail: Cell::new(true),
        };
        assert_eq!(
            cache.fill_and_lookup(&mut reader, IDENTITY, regular, '\u{00B9}'),
            MetricLookup::IoError
        );

        reader.fail.set(false);
        assert_eq!(
            cache.fill_and_lookup(&mut reader, IDENTITY, regular, '\u{00B9}'),
            MetricLookup::Found(native),
            "recovered read must return the pack's native glyph rather than a cached sentinel"
        );
    }

    /// Past every metric table the fake pack lays down.
    const KERNING_OFFSET: u32 = 1 << 20;

    fn kerned_face(
        style: u8,
        metrics_offset: u32,
        kerning_offset: u32,
        pairs: usize,
    ) -> FontPackFaceRecord {
        FontPackFaceRecord {
            kerning_offset,
            kerning_count: pairs as u32,
            ..face(style, metrics_offset)
        }
    }

    /// The kerning the visitor saw before each glyph of `text`, and whether
    /// every needed kerning lookup succeeded.
    fn kerns_checked(
        pack: &FakePack,
        cache: &mut MetricCache,
        only: FontPackFaceRecord,
        text: &str,
        previous: &mut Option<u16>,
    ) -> (Vec<i32>, bool) {
        let mut seen = Vec::new();
        let ok = for_each_metric(
            pack,
            cache,
            IDENTITY,
            |_| Some(only),
            text,
            FontStyle::Regular,
            previous,
            |_, glyph| seen.push(glyph.kern_fp),
        );
        (seen, ok)
    }

    /// The kerning the visitor saw before each glyph of `text`, asserting
    /// that no kerning read failed.
    fn kerns(
        pack: &FakePack,
        cache: &mut MetricCache,
        only: FontPackFaceRecord,
        text: &str,
        previous: &mut Option<u16>,
    ) -> Vec<i32> {
        let (seen, ok) = kerns_checked(pack, cache, only, text, previous);
        assert!(ok, "expected healthy kerning lookups for {text:?}");
        seen
    }

    const AV_TO: [(u16, u16, i16); 3] = [
        (b'A' as u16, b'V' as u16, -24),
        (b'T' as u16, b'o' as u16, -18),
        (b'V' as u16, 0x2019, 7),
    ];

    #[test]
    fn a_pair_is_kerned_before_its_right_glyph() {
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &AV_TO);
        let mut cache = MetricCache::new();

        let seen = kerns(&pack, &mut cache, regular, "AVA To V\u{2019}", &mut None);

        assert_eq!(seen, [0, -24, 0, 0, 0, -18, 0, 0, 7]);
        assert_eq!(pack.opens.get(), 1, "the table loads in the run's one open");
    }

    /// Pagination measures a line in pieces, so the pair has to survive
    /// from one call to the next, and a warm table has to answer it without
    /// the card.
    #[test]
    fn a_pair_split_across_calls_still_kerns_from_ram() {
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &AV_TO);
        let mut cache = MetricCache::new();
        kerns(&pack, &mut cache, regular, "AV", &mut None);
        let opens = pack.opens.get();
        let reads = pack.kerning_reads.get();

        let mut previous = None;
        assert_eq!(kerns(&pack, &mut cache, regular, "A", &mut previous), [0]);
        assert_eq!(previous, Some(b'A' as u16));
        assert_eq!(kerns(&pack, &mut cache, regular, "V", &mut previous), [-24]);

        assert_eq!(pack.opens.get(), opens);
        assert_eq!(pack.kerning_reads.get(), reads);
    }

    /// The built-in faces forget the glyph before at every style marker,
    /// one that names the running style included. Lines are stored with
    /// such markers, so an SD face has to break the pair there too or its
    /// lines measure differently from the way they are drawn.
    #[test]
    fn any_style_marker_ends_the_pair() {
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &AV_TO);
        let mut cache = MetricCache::new();

        let text = styled(&[("A", FontStyle::Regular), ("V", FontStyle::Regular)]);
        let mut previous = Some(b'A' as u16);
        let seen = kerns(&pack, &mut cache, regular, &text, &mut previous);

        assert_eq!(seen, [0, 0]);
        assert_eq!(previous, Some(b'V' as u16));
    }

    /// A trailing style marker that consumes the rest of the run must still
    /// clear `previous` so the next call does not kern across it.
    #[test]
    fn trailing_marker_ends_the_pair_for_the_next_call() {
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &AV_TO);
        let mut cache = MetricCache::new();

        // Warm path: the marker-only fragment finishes inside the cache loop.
        let mut previous = None;
        assert_eq!(kerns(&pack, &mut cache, regular, "A", &mut previous), [0]);
        assert_eq!(previous, Some(b'A' as u16));
        assert_eq!(
            kerns(&pack, &mut cache, regular, "\u{1b}0", &mut previous),
            []
        );
        assert_eq!(previous, None);
        assert_eq!(kerns(&pack, &mut cache, regular, "V", &mut previous), [0]);

        // Cold path: the first char triggers `finish_run`, followed by a trailing marker.
        let mut cold_cache = MetricCache::new();
        let mut previous = None;
        assert_eq!(
            kerns(&pack, &mut cold_cache, regular, "A\u{1b}0", &mut previous),
            [0]
        );
        assert_eq!(previous, None);
        assert_eq!(
            kerns(&pack, &mut cold_cache, regular, "V", &mut previous),
            [0]
        );
    }

    #[test]
    fn a_glyph_without_a_metric_kerns_as_a_question_mark() {
        let pairs = [(b'?' as u16, b'V' as u16, -9)];
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, pairs.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &pairs);
        let mut cache = MetricCache::new();

        // U+4E00 is outside the pack, so `?` is drawn for it.
        let seen = kerns(&pack, &mut cache, regular, "\u{4E00}V", &mut None);

        assert_eq!(seen, [0, -9]);
    }

    /// A face with no pairs, and a pair of glyphs that never kern, must not
    /// cost a table load.
    #[test]
    fn nothing_is_read_for_a_pair_that_cannot_kern() {
        let plain = face(0, METRICS_OFFSET);
        let kerned = kerned_face(1, METRICS_OFFSET * 400, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[plain, kerned]).with_kerning(kerned, &AV_TO);
        let mut cache = MetricCache::new();

        assert_eq!(kerns(&pack, &mut cache, plain, "AV", &mut None), [0, 0]);
        assert_eq!(
            kerns(&pack, &mut cache, kerned, "\u{00E9}\u{00E9}", &mut None),
            [0, 0]
        );

        assert_eq!(pack.kerning_reads.get(), 0);
    }

    /// One more face than there are tables: the first is read again when
    /// the run comes back to it, and still answers the same.
    #[test]
    fn an_evicted_table_is_read_again() {
        let faces: Vec<_> = (0..=KERNING_SLOTS)
            .map(|index| {
                kerned_face(
                    index as u8,
                    METRICS_OFFSET + index as u32 * 32_768,
                    KERNING_OFFSET + index as u32 * 64,
                    1,
                )
            })
            .collect();
        let mut pack = FakePack::with_faces(&faces);
        for (index, face) in faces.iter().enumerate() {
            pack = pack.with_kerning(*face, &[(b'A' as u16, b'V' as u16, -(index as i16) - 1)]);
        }
        let mut cache = MetricCache::new();

        for (index, face) in faces.iter().enumerate() {
            assert_eq!(
                kerns(&pack, &mut cache, *face, "AV", &mut None),
                [0, -(index as i32) - 1]
            );
        }
        let loads = pack.kerning_reads.get();
        assert_eq!(loads, KERNING_SLOTS + 1);

        // The newest table is resident, the oldest is not.
        assert_eq!(
            kerns(&pack, &mut cache, faces[KERNING_SLOTS], "AV", &mut None),
            [0, -(KERNING_SLOTS as i32) - 1]
        );
        assert_eq!(pack.kerning_reads.get(), loads);
        assert_eq!(kerns(&pack, &mut cache, faces[0], "AV", &mut None), [0, -1]);
        assert_eq!(pack.kerning_reads.get(), loads + 1);
    }

    /// A read that fails leaves no table behind and reports failure: the
    /// pair goes unkerned this once and the next run reads the table again.
    #[test]
    fn a_failed_kerning_read_is_retried() {
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &AV_TO);
        let mut cache = MetricCache::new();

        pack.kerning_readable.set(false);
        assert_eq!(
            kerns_checked(&pack, &mut cache, regular, "AV", &mut None),
            (vec![0, 0], false)
        );
        assert_eq!(
            cache.kerning(IDENTITY, regular, b'A' as u16, b'V' as u16),
            None
        );

        pack.kerning_readable.set(true);
        assert_eq!(kerns(&pack, &mut cache, regular, "AV", &mut None), [0, -24]);
        assert_eq!(
            cache.kerning(IDENTITY, regular, b'A' as u16, b'V' as u16),
            Some(-24)
        );
    }

    #[test]
    fn standalone_kerning_distinguishes_absent_pairs_from_read_failures() {
        let plain = face(0, METRICS_OFFSET);
        let kerned = kerned_face(1, METRICS_OFFSET * 400, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[plain, kerned]).with_kerning(kerned, &AV_TO);
        let mut cache = MetricCache::new();

        assert_eq!(
            kerning(&pack, &mut cache, IDENTITY, None, b'A' as u16, b'V' as u16),
            Some(0)
        );
        assert_eq!(
            kerning(
                &pack,
                &mut cache,
                IDENTITY,
                Some(plain),
                b'A' as u16,
                b'V' as u16
            ),
            Some(0)
        );

        pack.kerning_readable.set(false);
        assert_eq!(
            kerning(
                &pack,
                &mut cache,
                IDENTITY,
                Some(kerned),
                b'A' as u16,
                b'V' as u16
            ),
            None
        );

        pack.kerning_readable.set(true);
        pack.openable.set(false);
        assert_eq!(
            kerning(
                &pack,
                &mut cache,
                IDENTITY,
                Some(kerned),
                b'A' as u16,
                b'V' as u16
            ),
            None
        );

        pack.openable.set(true);
        assert_eq!(
            kerning(
                &pack,
                &mut cache,
                IDENTITY,
                Some(kerned),
                b'A' as u16,
                b'V' as u16
            ),
            Some(-24)
        );
        assert_eq!(
            kerning(
                &pack,
                &mut cache,
                IDENTITY,
                Some(kerned),
                b'B' as u16,
                b'V' as u16
            ),
            Some(0)
        );
    }

    /// The card going away must not change what a resident table answers.
    #[test]
    fn an_unopenable_pack_still_serves_resident_kerning() {
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, AV_TO.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &AV_TO);
        let mut cache = MetricCache::new();
        kerns(&pack, &mut cache, regular, "AV", &mut None);

        pack.openable.set(false);

        let (seen, ok) = kerns_checked(&pack, &mut cache, regular, "AV\u{2019}", &mut None);
        assert_eq!(
            seen,
            [0, -24, 0],
            "the uncached quote has no metric, so nothing kerns into it"
        );
        assert!(
            !ok,
            "an uncached glyph on an unopenable pack must report degraded"
        );
    }

    /// Pack bytes are external data. Pairs outside the kerning set are
    /// skipped, an adjustment past nine bits is clamped, and a list that
    /// stops rising ends where it does.
    #[test]
    fn a_malformed_kerning_list_loads_what_is_sound() {
        let pairs = [
            (b'A' as u16, b'V' as u16, -24),
            (0x00E9, b'V' as u16, -5),
            (b'T' as u16, b'o' as u16, -4000),
            (b'T' as u16, b'y' as u16, 4000),
            (b'B' as u16, b'V' as u16, -3),
            (b'W' as u16, b'a' as u16, -2),
        ];
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, pairs.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &pairs);
        let mut cache = MetricCache::new();

        assert_eq!(
            kerns(&pack, &mut cache, regular, "AVToTyBVWa", &mut None),
            [0, -24, 0, -256, 0, 255, 0, 0, 0, 0]
        );
    }

    /// The most pairs a face can carry, on every row: each one comes back,
    /// and a count past the limit reads only the limit.
    #[test]
    fn a_full_table_answers_every_pair() {
        let codepoints: Vec<u16> = (0x20..=0x7Eu16)
            .chain([0x2013, 0x2014, 0x2018, 0x2019, 0x201C, 0x201D, 0x2026])
            .collect();
        let mut pairs = Vec::new();
        'fill: for left in &codepoints {
            for right in &codepoints {
                if pairs.len() == FONT_PACK_MAX_KERNING_PAIRS + 5 {
                    break 'fill;
                }
                let adjust = (pairs.len() as i16 % 400) - 200;
                pairs.push((*left, *right, adjust));
            }
        }
        let regular = kerned_face(0, METRICS_OFFSET, KERNING_OFFSET, pairs.len());
        let pack = FakePack::with_faces(&[regular]).with_kerning(regular, &pairs);
        let mut cache = MetricCache::new();
        kerns(&pack, &mut cache, regular, "AV", &mut None);

        for (index, (left, right, adjust)) in pairs.iter().enumerate() {
            let want = if index < FONT_PACK_MAX_KERNING_PAIRS {
                i32::from(*adjust)
            } else {
                0
            };
            assert_eq!(
                cache.kerning(IDENTITY, regular, *left, *right),
                Some(want),
                "pair {index}"
            );
        }
    }

    /// The cache is a firmware static, so its size comes out of the main
    /// stack. This pins what each board pays.
    #[test]
    fn the_cache_stays_inside_its_static_budget() {
        let bytes = core::mem::size_of::<MetricCache>();
        if cfg!(feature = "device-x3") {
            assert!(
                bytes <= 5_272,
                "X3 must not grow past the old cache: {bytes}"
            );
        } else {
            assert!(bytes <= 9_880, "{bytes}");
        }
    }

    #[test]
    fn the_layout_identity_moves_with_the_pack_and_keeps_zero() {
        assert_eq!(layout_identity(0), 0);
        assert_ne!(layout_identity(IDENTITY), IDENTITY);
        assert_ne!(layout_identity(IDENTITY), layout_identity(IDENTITY ^ 1));
        assert_ne!(layout_identity(IDENTITY), 0);
    }

    #[test]
    fn for_each_metric_reports_metric_io_and_open_failures_but_not_missing_glyphs() {
        struct FailingPack;
        impl PackSource for FailingPack {
            fn with_reader(&self, read: &mut dyn FnMut(&mut dyn PackReader)) -> bool {
                struct FailReader;
                impl PackReader for FailReader {
                    fn read_records(&mut self, _: u32, _: &mut [MetricRecord]) -> Option<()> {
                        None
                    }
                    fn read_bytes(&mut self, _: u32, _: &mut [u8]) -> Option<()> {
                        None
                    }
                }
                read(&mut FailReader);
                true
            }
        }
        struct UnopenablePack;
        impl PackSource for UnopenablePack {
            fn with_reader(&self, _: &mut dyn FnMut(&mut dyn PackReader)) -> bool {
                false
            }
        }

        let regular = face(0, METRICS_OFFSET);
        let mut cache = MetricCache::new();
        let mut prev = None;
        let ok = for_each_metric(
            &FailingPack,
            &mut cache,
            IDENTITY,
            |_| Some(regular),
            "A",
            FontStyle::Regular,
            &mut prev,
            |_, glyph| assert_eq!(glyph.metric, None),
        );
        assert!(!ok, "ASCII slot read failure must report degraded");

        let mut cache = MetricCache::new();
        let mut prev = None;
        let ok = for_each_metric(
            &UnopenablePack,
            &mut cache,
            IDENTITY,
            |_| Some(regular),
            "A",
            FontStyle::Regular,
            &mut prev,
            |_, glyph| assert_eq!(glyph.metric, None),
        );
        assert!(!ok, "unopenable pack on cache miss must report degraded");

        let empty_face = FontPackFaceRecord {
            metric_count: 0,
            ..regular
        };
        let pack = FakePack::with_faces(&[empty_face]);
        let mut cache = MetricCache::new();
        let mut prev = None;
        let ok = for_each_metric(
            &pack,
            &mut cache,
            IDENTITY,
            |_| Some(empty_face),
            "A",
            FontStyle::Regular,
            &mut prev,
            |_, glyph| assert_eq!(glyph.metric, None),
        );
        assert!(ok, "genuinely absent glyph on readable pack stays clean");
    }
}
