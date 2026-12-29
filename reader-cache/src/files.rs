use crate::layout;
use crate::store::{
    FontPackEntry, FontPackFile, ReaderStore, MAX_BOOK_SECTIONS, MAX_FONT_PACKS, MAX_SD_TOC_ITEMS,
    MAX_SD_TOC_TEXT_BYTES,
};
use core::ops::ControlFlow;
use display::font::FontStyle;
use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use heapless::String;
use proto::anchor::ContentAnchor;
use proto::cache::{
    book_v2_title_offset, decode_block, decode_book_v2_header, decode_book_v2_section, decode_page,
    decode_section_v2_header, decode_toc, decode_toc_chapter, decode_toc_file_header, encode_block,
    encode_book_v2_header, encode_book_v2_section, encode_content_header,
    encode_content_record_header, encode_page, encode_section_v2_header, encode_toc,
    encode_toc_file_header, section_file_name, BookV2Header, BookV2SectionRecord, ContentHeader,
    ContentImageKind, ContentRecordHeader, SectionV2Header, TocFileHeader, BLOCK_ANCHOR_BYTES,
    BLOCK_RECORD_BYTES, BOOK_V2_HEADER_BYTES, BOOK_V2_SECTION_RECORD_BYTES, CACHE_BOOK_FILE,
    CACHE_CONTENT_FILE, CACHE_COVER_FILE, CACHE_ROOT_DIR, CACHE_SECTIONS_DIR,
    CACHE_SECTION_FILE_BYTES, CACHE_STATE_FILE, CACHE_TOC_FILE, CACHE_V2_DIR, CONTENT_HEADER_BYTES,
    CONTENT_RECORD_HEADER_BYTES, PAGE_ANCHOR_BYTES, PAGE_RECORD_BYTES, SECTION_V2_HEADER_BYTES,
    TOC_CHAPTER_RECORD_BYTES, TOC_FILE_HEADER_BYTES, TOC_RECORD_BYTES,
};
use proto::font_pack::{
    decode_font_pack_name, FontPackFaceRecord, FontPackHeader, FONT_PACK_DIR,
    FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_HEADER_BYTES,
};

use proto::durable::{
    decode_durable_record, encode_durable_record, generation_is_newer, DURABLE_MAX_BYTES,
    DURABLE_OVERHEAD,
};

/// What one generation file had to say.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GenerationRead {
    /// A record, and the generation it carries.
    Valid(u32),
    /// Missing, short, oversized, or corrupt. A durable answer: reading it
    /// again gets the same one.
    Absent,
    /// The card would not answer. Not evidence about the record.
    Fault,
}

impl GenerationRead {
    /// The generation when one was readable, for callers with nothing to do
    /// about a fault.
    fn valid(self) -> Option<u32> {
        match self {
            Self::Valid(generation) => Some(generation),
            Self::Absent | Self::Fault => None,
        }
    }
}

/// Read and validate one durable generation file; `payload` receives the
/// record body.
fn read_generation_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    directory: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
    magic: [u8; 4],
    payload: &mut [u8],
) -> GenerationRead
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(total) = payload.len().checked_add(DURABLE_OVERHEAD) else {
        return GenerationRead::Absent;
    };
    if total > DURABLE_MAX_BYTES {
        return GenerationRead::Absent;
    }
    let file = match directory.open_file_in_dir(name, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return GenerationRead::Absent,
        Err(_) => return GenerationRead::Fault,
    };
    if file.length() as usize != total {
        return GenerationRead::Absent;
    }
    let mut bytes = [0u8; DURABLE_MAX_BYTES];
    if read_exact_file(&file, &mut bytes[..total]).is_err() {
        return GenerationRead::Fault;
    }
    match decode_durable_record(magic, &bytes[..total], payload) {
        Some(generation) => GenerationRead::Valid(generation),
        None => GenerationRead::Absent,
    }
}

/// What an A/B pair had to say, with the newest valid record in `payload`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TwoGenerationRead {
    /// At least one side held a record, and `payload` has the newest of what
    /// could be read.
    ///
    /// `saw_both` is false when the other side refused, so a newer record may
    /// sit behind that refusal, and the two kinds of caller want opposite
    /// things about it. A record with a legacy file behind it takes what it
    /// can get. A reading place refuses, having a bounded retry that recovers
    /// the newer one.
    ///
    /// `newest` is which of the two names held it, for a caller that has to
    /// treat the sides differently and must not ask the card a second time.
    Found { saw_both: bool, newest: usize },
    /// Neither side holds a record.
    Absent,
    /// Neither side could be read, so there is no saying whether one is there.
    Fault,
}

impl TwoGenerationRead {
    /// Whether a record came back at all, for the callers with nothing better
    /// to fall back on than an older file.
    fn found(self) -> bool {
        matches!(self, Self::Found { .. })
    }
}

/// Read the newest valid generation out of an A/B file pair into `payload`.
fn read_two_generation<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    directory: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    names: [&str; 2],
    magic: [u8; 4],
    payload: &mut [u8],
) -> TwoGenerationRead
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut other = [0u8; DURABLE_MAX_BYTES];
    let a = read_generation_file(directory, names[0], magic, payload);
    let b = read_generation_file(directory, names[1], magic, &mut other[..payload.len()]);
    match (a.valid(), b.valid()) {
        // A refusal is an absence of evidence only while nothing else
        // answered. One readable side is a record this book really has, at
        // worst one generation behind whatever the refused side holds, and
        // the callers that miss here fall through to an older file or to
        // nothing at all.
        (None, None) if a == GenerationRead::Fault || b == GenerationRead::Fault => {
            TwoGenerationRead::Fault
        }
        (None, None) => TwoGenerationRead::Absent,
        (Some(_), None) => TwoGenerationRead::Found {
            saw_both: b != GenerationRead::Fault,
            newest: 0,
        },
        (None, Some(_)) => {
            payload.copy_from_slice(&other[..payload.len()]);
            TwoGenerationRead::Found {
                saw_both: a != GenerationRead::Fault,
                newest: 1,
            }
        }
        (Some(a), Some(b)) if generation_is_newer(b, a) => {
            payload.copy_from_slice(&other[..payload.len()]);
            TwoGenerationRead::Found {
                saw_both: true,
                newest: 1,
            }
        }
        (Some(_), Some(_)) => TwoGenerationRead::Found {
            saw_both: true,
            newest: 0,
        },
    }
}

/// Write one whole record over a file that is already exactly that long.
///
/// Truncating first frees the cluster chain and allocates it again for the
/// same single cluster, measured at 7.8 ms per call on an X3.
///
/// A wrong-sized or missing file still truncates: a short record left over a
/// longer file reads as corrupt, since `decode_durable_record` requires an
/// exact length. That length check and the record's checksum are also what
/// make an interrupted overwrite safe, alongside the A/B pair that keeps a
/// good copy in the other file.
fn write_fixed_record<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    directory: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
    record: &[u8],
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if let Ok(file) = directory.open_file_in_dir(name, Mode::ReadWriteAppend) {
        if file.length() as usize == record.len() {
            file.seek_from_start(0).map_err(|_| ())?;
            return file.write(record).map_err(|_| ());
        }
    }
    let file = directory
        .open_file_in_dir(name, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;
    file.write(record).map_err(|_| ())
}

/// Write `payload` as the next generation of an A/B file pair, overwriting
/// the *older* side so the newest survivor is never the one mid-write, then
/// prove the write by re-reading it through the validating read path.
///
/// `earlier_len` is the payload length of a record earlier firmware left in
/// the same pair, when it had another one. Such a record is still read until
/// one of this length lands, so it is a survivor too: the write goes to the
/// other side and numbers on from it.
fn write_two_generation<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    directory: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    names: [&str; 2],
    magic: [u8; 4],
    payload: &[u8],
    earlier_len: Option<usize>,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut scratch = [0u8; DURABLE_MAX_BYTES];
    let mut a = read_generation_file(directory, names[0], magic, &mut scratch[..payload.len()]);
    let mut b = read_generation_file(directory, names[1], magic, &mut scratch[..payload.len()]);
    if let (GenerationRead::Absent, GenerationRead::Absent, Some(len)) = (a, b, earlier_len) {
        a = read_generation_file(directory, names[0], magic, &mut scratch[..len]);
        b = read_generation_file(directory, names[1], magic, &mut scratch[..len]);
    }
    // Whatever this write lands has to beat what the other side holds, and
    // only a side that read cleanly says what that is. One readable side sets
    // the number and the write goes to the other, overwriting it. With
    // neither readable and one of them refused, a refusal could be hiding a
    // generation higher than anything this write could claim: the write would
    // land, verify against its own target, and lose to the other side on the
    // next read, having reported success. Two absent sides are a fresh pair
    // and safe to number from one.
    if a.valid().is_none()
        && b.valid().is_none()
        && (a == GenerationRead::Fault || b == GenerationRead::Fault)
    {
        return Err(());
    }
    let (target, generation) = match (a.valid(), b.valid()) {
        (Some(a), Some(b)) if generation_is_newer(b, a) => (0, b.wrapping_add(1)),
        (Some(a), Some(_)) => (1, a.wrapping_add(1)),
        (Some(a), None) => (1, a.wrapping_add(1)),
        (None, Some(b)) => (0, b.wrapping_add(1)),
        (None, None) => (0, 1),
    };
    let mut record = [0u8; DURABLE_MAX_BYTES];
    let total = encode_durable_record(magic, generation, payload, &mut record)?;
    write_fixed_record(directory, names[target], &record[..total])?;
    let mut verify = [0u8; DURABLE_MAX_BYTES];
    let verified = read_generation_file(
        directory,
        names[target],
        magic,
        &mut verify[..payload.len()],
    );
    if verified.valid() == Some(generation) && &verify[..payload.len()] == payload {
        Ok(())
    } else {
        Err(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheLoadResult {
    Hit { pages: usize, repaginated: bool },
    Miss,
    Invalid,
    TooShort { pages: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookIndexLoadResult {
    Hit {
        /// The index was published mid-build and a walk meant to come back for
        /// the rest. Whether that walk still exists is the caller's to know;
        /// see `app_core::storage_loop::partial_index_is_usable`.
        unfinished: bool,
    },
    Miss,
    Invalid,
}

#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and every caller only branches on success.
pub fn ensure_v2_cache_dirs<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let book = claim_v2_book_dir(root, owner).map_err(|_| ())?;
    let _ = open_or_make_sections_dir(&book)?;
    Ok(())
}

/// The book's `SECTIONS` directory, made if missing. A *file* under that
/// name, which nothing of ours writes, is cleared first: the book's cache
/// directory is this firmware's own, and a stray file there otherwise
/// fails every build and so every open of the book, which reads as a book
/// that cannot be read rather than a cache that can be remade. The clear
/// frees the file's clusters, which a bare entry delete leaves allocated
/// under no name.
fn open_or_make_sections_dir<
    'a,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &'a Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Result<Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if let Err(embedded_sdmmc::Error::OpenedFileAsDir) = book.open_dir(CACHE_SECTIONS_DIR) {
        if upload_store::remove_file_reclaiming_clusters(book, CACHE_SECTIONS_DIR)
            == upload_store::RemoveStatus::Failed
        {
            return Err(());
        }
    }
    open_or_make_dir(book, CACHE_SECTIONS_DIR)
}

const POSITION_FILE: &str = "POS.BIN";
const POSITION_GENERATIONS: [&str; 2] = ["POSA.BIN", "POSB.BIN"];
/// MarigoldOS v0.4.x durable-position magic; keep byte-identical so cards
/// carry reading positions between the two firmwares.
const POSITION_DURABLE_MAGIC: [u8; 4] = *b"MGPS";
const POSITION_BYTES: usize = proto::nvm::PositionRecord::ENCODED_LEN;

/// Panel-geometry salt mixed into the position checksum. The stored screen
/// is a page-within-chapter index under this panel's pagination, so a
/// position written on a differently sized panel (an SD card moved between
/// an X4 and an X3) is meaningless. Zero on the X4 keeps every existing
/// POS.BIN validating byte-for-byte; the X3's non-zero salt makes an
/// X4-written record fail the checksum, so the reader resumes at book start
/// rather than a stale page. The chapter would survive, but there is no
/// separate progress source to reconcile it against, so full reset is the
/// honest fallback.
const POSITION_GEOMETRY_SALT: u32 = (display::WIDTH as u32 ^ display::HEIGHT as u32) ^ (800 ^ 480);

// The salt must vanish on the X4 or an upgrade would reject every existing
// POS.BIN; guard the backward-compat guarantee at compile time.
#[cfg(not(feature = "device-x3"))]
const _: () = assert!(POSITION_GEOMETRY_SALT == 0);

fn encode_position(chapter: u16, screen: u32) -> [u8; POSITION_BYTES] {
    proto::nvm::PositionRecord { chapter, screen }.encode(POSITION_GEOMETRY_SALT)
}

fn decode_position(bytes: &[u8]) -> Option<(u16, u32)> {
    proto::nvm::PositionRecord::decode(bytes, POSITION_GEOMETRY_SALT)
        .map(|record| (record.chapter, record.screen))
}

/// Where per-copy reading places live, beside the caches rather than inside
/// one, because a place belongs to the copy and a cache belongs to a file.
const PLACES_DIR: &str = "PLACES";
/// The two generations one copy's place is written across, the same pair the
/// per-book position files use, in a directory named from the copy's id.
const PLACE_GENERATIONS: [&str; 2] = ["POSA.BIN", "POSB.BIN"];
const PLACE_DURABLE_MAGIC: [u8; 4] = *b"X4PL";

/// A copy's directory name: eight hex digits of a hash of its id, which is
/// the whole 8.3 stem. The id is 32 hex digits and no FAT name holds it, so
/// the record inside carries it in full and a reader checks it.
fn place_dir_name(id: proto::identity::BookId) -> heapless::String<8> {
    let mut hash = 0x811C_9DC5u32;
    for byte in id.to_bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let mut out = heapless::String::<8>::new();
    for shift in (0..8).rev() {
        let nibble = (hash >> (shift * 4)) & 0xF;
        let _ = out.push(char::from_digit(nibble, 16).unwrap_or('0'));
    }
    out
}

/// Why a place could not be stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceDenied {
    /// The card refused a read or a write.
    Fault,
    /// Another copy's id already holds this directory. Its place stays, and
    /// this copy has nowhere durable to put one.
    Taken,
}

/// What a place should record as the source it was resolved against.
///
/// The copy's length, which is content rather than location: a move changes
/// where the file sits and leaves this alone, which is the whole point of
/// storing it instead of the locator-derived cache identity.
pub const fn place_source_for(byte_size: u32) -> proto::nvm::PlaceSource {
    proto::nvm::PlaceSource { byte_size }
}

/// Store where a reader left off in one copy.
///
/// The anchor is content, so this survives every layout change and every move
/// of the file. What it does not survive is the copy being forgotten, which
/// is the point: a place belongs to a `BookId`.
///
/// `source` records the content the anchor was resolved against rather than
/// the location, so a move leaves it alone. `progression` is how far through
/// the book the reader was, and `None` while no complete pagination has said
/// how long the book is.
pub fn write_place<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    id: proto::identity::BookId,
    anchor: proto::anchor::ContentAnchor,
    source: proto::nvm::PlaceSource,
    progression: Option<u16>,
) -> Result<(), PlaceDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    write_place_with_position(root, id, anchor, source, progression, None)
}

/// Store where a reader left off in one copy alongside the page the app was
/// showing when it saved, and the pagination that page was counted in.
pub fn write_place_with_position<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    id: proto::identity::BookId,
    anchor: proto::anchor::ContentAnchor,
    source: proto::nvm::PlaceSource,
    progression: Option<u16>,
    position: Option<proto::nvm::PlacePage>,
) -> Result<(), PlaceDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = open_or_make_dir(root, CACHE_ROOT_DIR).map_err(|_| PlaceDenied::Fault)?;
    let places = open_or_make_dir(&cache_root, PLACES_DIR).map_err(|_| PlaceDenied::Fault)?;
    let name = place_dir_name(id);
    let copy = open_or_make_dir(&places, name.as_str()).map_err(|_| PlaceDenied::Fault)?;
    match read_place_owner_in(&copy) {
        Ok(Some(owner)) if owner != id => return Err(PlaceDenied::Taken),
        // Whether another copy holds this directory is exactly what the card
        // declined to say, so publishing into it would be a guess.
        Err(()) => return Err(PlaceDenied::Fault),
        Ok(_) => {}
    }
    write_two_generation(
        &copy,
        PLACE_GENERATIONS,
        PLACE_DURABLE_MAGIC,
        &proto::nvm::PlaceRecord {
            id,
            anchor,
            source,
            progression,
            position,
        }
        .encode(),
        None,
    )
    .map_err(|_| PlaceDenied::Fault)
}

/// Save position and durable place for a loaded book, using its retained snapshot.
///
/// This does not consult the catalog, resident catalog window, or staged/active book:
/// the position and anchor are strictly tied to the loaded book whose content arena
/// is resident in `library`.
///
/// `may_replace_place` false is a restore's hold on a page the reader did not
/// choose, so neither record moves: the position file is the place an open
/// falls back to.
#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and every caller only branches on success.
pub fn close_out_loaded_book<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &ReaderStore,
    record: proto::nvm::AppStateRecord,
    may_replace_place: bool,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(loaded) = library.loaded_book_snapshot() else {
        cache_log!("storage: refusing to close out with no loaded book snapshot");
        return Err(());
    };
    if (record.source_hash, record.source_size) != loaded.identity {
        cache_log!("storage: refusing to close out with mismatched loaded book identity");
        return Err(());
    }
    if !may_replace_place {
        return Ok(());
    }
    let key = proto::cache::cache_key_from(loaded.identity.0);
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root: loaded.root,
        locator: loaded.path,
    };
    // A path that drops the resident pages leaves no anchor in RAM, and the
    // section file on the card holds the same one.
    let anchor = loaded.copy_id.map(|id| {
        (
            id,
            match library.anchor_for_global_page(record.screen) {
                Some(anchor) => CachedAnchor::Found(anchor),
                None => {
                    anchor_of_cached_page(root, &owner, library, loaded.identity, record.screen)
                }
            },
        )
    });
    let place = match anchor {
        Some((id, CachedAnchor::Found(anchor))) => {
            let source = place_source_for(loaded.identity.1);
            let progression = if library.book_index_is_partial() {
                match read_place(root, id) {
                    PlaceRead::Found(place) => place.progression,
                    PlaceRead::Absent => None,
                    PlaceRead::Fault => {
                        cache_log!("storage: the place read failed; leaving the save owed");
                        return Err(());
                    }
                }
            } else {
                let total = library.advertised_page_count();
                Some(proto::anchor::encode_progression(record.screen, total))
            };
            match write_place_with_position(
                root,
                id,
                anchor,
                source,
                progression,
                Some(proto::nvm::PlacePage {
                    chapter: record.chapter,
                    page: record.screen,
                    layout: library.page_layout(),
                }),
            ) {
                Ok(()) => Ok(()),
                Err(PlaceDenied::Taken) => {
                    cache_log!("storage: another copy holds this place directory");
                    Ok(())
                }
                Err(PlaceDenied::Fault) => {
                    cache_log!("storage: the place write failed");
                    Err(())
                }
            }
        }
        // The card would not say whether it holds this page's anchor, so the
        // place stays and the save stays owed. The position below still
        // lands: it is the page either way.
        Some((_, CachedAnchor::Fault)) => {
            cache_log!("storage: the section read failed; leaving the save owed");
            Err(())
        }
        Some((_, CachedAnchor::Absent)) | None => Ok(()),
    };
    let position = match write_position_file(root, &owner, record.chapter, record.screen) {
        Ok(()) => Ok(true),
        Err(ClaimDenied::Foreign) => {
            cache_log!("storage: departing position refused by a foreign claim");
            Ok(false)
        }
        Err(ClaimDenied::Fault) => Err(()),
    };
    // The card says it holds no anchor for this page, so a place stored for an
    // earlier page would win the next open over the position just written.
    // Only once that position is on the card does removing the place lose
    // nothing.
    let forgotten = match (anchor, position) {
        (Some((id, CachedAnchor::Absent)), Ok(true)) => {
            cache_log!(
                "storage: no anchor for page {}; removing the older place",
                record.screen
            );
            forget_place(root, id)
        }
        _ => Ok(()),
    };
    place.and(position.map(|_| ())).and(forgotten)
}

/// What the card holds for one page's anchor.
///
/// Three answers, for the reason [`PlaceRead`] has three: a save that reads
/// "no anchor" removes the stored place, so a card that would not answer has
/// to be a different answer from one that says there is nothing to find.
#[derive(Clone, Copy)]
enum CachedAnchor {
    /// The anchor, from a section file this layout, font, and source wrote.
    Found(ContentAnchor),
    /// The card answered and holds nothing to believe: no section for the
    /// page, a file another layout or source wrote, a page past its end, a
    /// directory this book does not hold, or a section path whose entry is
    /// the wrong kind. Durable: the next look gets the same answer.
    Absent,
    /// The card would not answer. Evidence of nothing.
    Fault,
}

impl CachedAnchor {
    /// The anchor when there was one, for a caller that treats a refusal as a
    /// miss.
    fn found(self) -> Option<ContentAnchor> {
        match self {
            Self::Found(anchor) => Some(anchor),
            Self::Absent | Self::Fault => None,
        }
    }
}

/// The anchor of a global page, read from the section file holding it.
///
/// For a save after the resident pages were dropped. The file is checked
/// against this layout, font, and source the way a place resolve checks it.
#[inline(never)]
fn anchor_of_cached_page<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    library: &ReaderStore,
    source_identity: (u32, u32),
    global: u32,
) -> CachedAnchor
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(section) = library.section_for_global_page(global) else {
        return CachedAnchor::Absent;
    };
    let Some(within) = global
        .checked_sub(section.start_page)
        .and_then(|page| u16::try_from(page).ok())
    else {
        return CachedAnchor::Absent;
    };
    read_section_page_anchor(root, owner, library, source_identity, &section, within)
}

/// Remove this copy's place, when the card holds one under its id.
///
/// A directory another copy's id holds is left alone, as a write leaves it.
#[inline(never)]
fn forget_place<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    id: proto::identity::BookId,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut dir = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(()),
        Err(_) => return Err(()),
    };
    for step in [PLACES_DIR, place_dir_name(id).as_str()] {
        match dir.change_dir(step) {
            Ok(()) => {}
            Err(embedded_sdmmc::Error::NotFound) => return Ok(()),
            Err(_) => return Err(()),
        }
    }
    // One look says whose place this is and which side is newer. A second
    // look could be refused where the first was not, and a refused side reads
    // like an empty one, so the order would be a guess.
    let mut bytes = [0u8; proto::nvm::PlaceRecord::ENCODED_LEN];
    let newest = match read_place_pair(&dir, &mut bytes) {
        TwoGenerationRead::Absent => return Ok(()),
        TwoGenerationRead::Found {
            saw_both: true,
            newest,
        } => newest,
        // A side that would not answer may be the newer one.
        TwoGenerationRead::Found {
            saw_both: false, ..
        }
        | TwoGenerationRead::Fault => return Err(()),
    };
    match proto::nvm::PlaceRecord::decode_owner(&bytes) {
        Some(owner) if owner == id => {}
        _ => return Ok(()),
    }
    // The older side goes first, so a cut between the two removals leaves the
    // newer place rather than an older one.
    for side in [1 - newest, newest] {
        if upload_store::remove_file_reclaiming_clusters(&dir, PLACE_GENERATIONS[side])
            == upload_store::RemoveStatus::Failed
        {
            return Err(());
        }
    }
    match read_place_owner_in(&dir) {
        Ok(None) => Ok(()),
        Ok(Some(_)) | Err(()) => Err(()),
    }
}

/// What the card says about where the reader left off in this copy.
///
/// Three answers, not two. A card that refuses a read has said nothing about
/// the place, and treating that as "no place stored" turns an exact position
/// into a page fallback or into nothing, with no later look to correct it.
/// The same reasoning the cache claim is built on: failure to read ownership
/// is not evidence that there is no owner.
///
/// The whole record comes back. Whether the anchor can be believed depends on
/// the source stored beside it, which is the caller's question to ask.
pub enum PlaceRead {
    /// A record this copy owns.
    Found(proto::nvm::PlaceRecord),
    /// Nothing legible stored for it, or a directory another copy's id holds,
    /// which reads as absent for the same reason a write is refused. Durable
    /// either way: the next look gets the same answer.
    Absent,
    /// The card would not say.
    Fault,
}

impl PlaceRead {
    /// The record when there was one. For callers asking whether a place
    /// exists rather than what the card could tell them.
    pub fn found(self) -> Option<proto::nvm::PlaceRecord> {
        match self {
            Self::Found(record) => Some(record),
            Self::Absent | Self::Fault => None,
        }
    }
}

pub fn read_place<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    id: proto::identity::BookId,
) -> PlaceRead
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut dir = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return PlaceRead::Absent,
        Err(_) => return PlaceRead::Fault,
    };
    for step in [PLACES_DIR, place_dir_name(id).as_str()] {
        match dir.change_dir(step) {
            Ok(()) => {}
            Err(embedded_sdmmc::Error::NotFound) => return PlaceRead::Absent,
            Err(_) => return PlaceRead::Fault,
        }
    }
    match read_place_in(&dir) {
        PlaceRead::Found(record) if record.id != id => PlaceRead::Absent,
        answer => answer,
    }
}

/// Read a copy's place pair into `bytes`: a current record if either side
/// holds one, and a version 1 record only when neither does.
///
/// Not newest-generation-wins across formats: the first save after an upgrade
/// reads neither v1 side, numbers its record from one, and can leave a v1
/// record with a higher generation in the other side.
fn read_place_pair<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    copy: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    bytes: &mut [u8; proto::nvm::PlaceRecord::ENCODED_LEN],
) -> TwoGenerationRead
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match read_two_generation(copy, PLACE_GENERATIONS, PLACE_DURABLE_MAGIC, bytes) {
        TwoGenerationRead::Absent => read_two_generation(
            copy,
            PLACE_GENERATIONS,
            PLACE_DURABLE_MAGIC,
            &mut bytes[..proto::nvm::PlaceRecord::V1_ENCODED_LEN],
        ),
        answer => answer,
    }
}

fn read_place_owner_in<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    copy: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Result<Option<proto::identity::BookId>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut bytes = [0u8; proto::nvm::PlaceRecord::ENCODED_LEN];
    match read_place_pair(copy, &mut bytes) {
        TwoGenerationRead::Fault
        | TwoGenerationRead::Found {
            saw_both: false, ..
        } => Err(()),
        TwoGenerationRead::Absent => Ok(None),
        TwoGenerationRead::Found { saw_both: true, .. } => {
            Ok(proto::nvm::PlaceRecord::decode_owner(&bytes))
        }
    }
}

fn read_place_in<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    copy: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> PlaceRead
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut bytes = [0u8; proto::nvm::PlaceRecord::ENCODED_LEN];
    match read_place_pair(copy, &mut bytes) {
        TwoGenerationRead::Fault => PlaceRead::Fault,
        TwoGenerationRead::Absent => PlaceRead::Absent,
        // A record with the other side unread is one generation behind at
        // best, and this is the caller that can do better than take it: the
        // open lands provisionally and the settle slices ask again, and while
        // they do, the place waiting holds the card's copy against the save
        // that would write this older one back over it.
        TwoGenerationRead::Found {
            saw_both: false, ..
        } => PlaceRead::Fault,
        TwoGenerationRead::Found { saw_both: true, .. } => {
            match proto::nvm::PlaceRecord::decode(&bytes) {
                Some(record) => PlaceRead::Found(record),
                None => PlaceRead::Absent,
            }
        }
    }
}

/// Per-book reading position beside the book's cache records, so
/// switching books does not abandon the previous one's place.
///
/// The error distinguishes a card fault, which is retryable and worth
/// failing a transaction over, from a foreign active claim, which is
/// deliberate and durable: while a full-hash twin holds the key this book's
/// position is unpersistable by design, and blocking every book switch on
/// that would trade a lost place for a stuck reader.
pub fn write_position_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    chapter: u16,
    screen: u32,
) -> Result<(), ClaimDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // Claims: a position write may be the first thing to create the
    // directory, and a full-hash twin's directory must not take another
    // book's place in it.
    let book = claim_v2_book_dir(root, owner)?;
    write_two_generation(
        &book,
        POSITION_GENERATIONS,
        POSITION_DURABLE_MAGIC,
        &encode_position(chapter, screen),
        None,
    )
    .map_err(|_| ClaimDenied::Fault)
}

/// Record what a copy is, beside the claim that says whose directory it is.
///
/// Takes a freshly hashed digest for the reason [`carry_position`] does: a
/// writer that accepted the cached form could persist a claim about bytes
/// nobody read.
///
/// Merged rather than replaced, so an absence cannot erase a fact: a witness
/// that read the bytes but not the directory entry has a digest and no
/// chain, and an older claim has neither and may still learn one.
///
/// Called once per copy by the background reading of a book's bytes, which
/// is where a book nobody uploaded gets a digest at all.
pub fn record_cache_evidence<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    cluster: Option<u32>,
    digest: Option<proto::source::SourceDigest>,
) -> Result<(), ClaimDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let book = claim_v2_book_dir(root, owner)?;
    // A failed read is refused rather than merged over: defaulting it to
    // empty would let one transient fault erase the half of the evidence
    // this call is not the one supplying.
    let held = match read_stored_claim(&book) {
        StoredClaim::Present { evidence, .. } => evidence,
        StoredClaim::Absent => proto::cache::CacheEvidence::default(),
        StoredClaim::Fault => return Err(ClaimDenied::Fault),
    };
    let merged = proto::cache::CacheEvidence {
        cluster: cluster.or(held.cluster),
        // Downgraded on the way onto the card, which is the only direction
        // the fence allows: what comes back off a card is evidence, and what
        // goes onto one has to have been read from the bytes.
        digest: digest
            .map(proto::source::CachedSourceDigest::new)
            .or(held.digest),
    };
    if merged == held {
        return Ok(());
    }
    write_book_dir_claim(&book, owner, false, Some(&merged)).map_err(|_| ClaimDenied::Fault)
}

/// Carry a reading position from a book's old cache key to its new one.
/// Takes a [`proto::source::SourceDigest`], not the cached form, so the
/// caller must have hashed the destination's bytes.
///
/// The claim lands before the position, and the old copy is left in place,
/// so an interruption loses nothing. `Ok(false)` means there was no position.
/// Only [`carry_for_move`] calls this, on a move the scan has proved.
pub fn carry_position<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    from: &proto::cache::CacheOwner<'_>,
    to: &proto::cache::CacheOwner<'_>,
    confirmed: proto::source::SourceDigest,
    cluster: Option<u32>,
) -> Result<bool, ClaimDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let evidence = &proto::cache::CacheEvidence {
        cluster,
        digest: Some(proto::source::CachedSourceDigest::new(confirmed)),
    };
    let Some((chapter, screen)) = read_position_file(root, from) else {
        return Ok(false);
    };
    if from.key == to.key {
        // Both locators share one key, so only the claim changes, written past
        // the claim gate. It overwrites the evidence a retry reads, so call
        // this only after the move is durable; see `carry_for_move`.
        let mut book = root
            .open_dir(CACHE_ROOT_DIR)
            .map_err(|_| ClaimDenied::Fault)?;
        book.change_dir(CACHE_V2_DIR)
            .map_err(|_| ClaimDenied::Fault)?;
        book.change_dir(to.key).map_err(|_| ClaimDenied::Fault)?;
        write_book_dir_claim(&book, to, false, Some(evidence)).map_err(|_| ClaimDenied::Fault)?;
        return Ok(true);
    }
    // Keep the markers: a retry re-binds the carried headers under them.
    let book = claim_v2_book_dir_settling(root, to, false)?;
    write_book_dir_claim(&book, to, false, Some(evidence)).map_err(|_| ClaimDenied::Fault)?;
    write_two_generation(
        &book,
        POSITION_GENERATIONS,
        POSITION_DURABLE_MAGIC,
        &encode_position(chapter, screen),
        None,
    )
    .map_err(|_| ClaimDenied::Fault)?;
    Ok(true)
}

/// What a book's own claim records of its bytes, when it records anything.
///
/// For a caller deciding whether reading the book again would tell the card
/// something it does not already know. `None` covers every reason not to
/// bother distinguishing: no directory, no claim, another book's claim, or
/// one written before claims carried evidence.
pub fn recorded_evidence<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Option<proto::cache::CacheEvidence>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let cache = cache_root.open_dir(CACHE_V2_DIR).ok()?;
    let book = cache.open_dir(owner.key).ok()?;
    match book_dir_claim(&book, owner) {
        ClaimState::MineActive | ClaimState::MineReleased => match read_stored_claim(&book) {
            StoredClaim::Present { evidence, .. } => Some(evidence),
            _ => None,
        },
        _ => None,
    }
}

/// What one proven move carried. The halves are independent: a failed
/// position write does not cancel the pagination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MoveCarry {
    /// Whether a legacy reading position was brought across.
    pub place: Result<bool, ClaimDenied>,
    /// Whether the pagination was brought across, and how.
    pub pagination: Result<Option<CarriedPagination>, ClaimDenied>,
}

/// Carry the legacy position, then the pagination, for a move the scan has
/// proved. Each is attempted whatever became of the other. Headers are
/// re-bound from `old_identity` to `new_identity`, each a `(source_hash, size)`.
///
/// `digest` must come from hashing the bytes at the new place; the ledger
/// passes on the one the scan computed to prove the move. This runs before
/// the ledger records the move, so a reset retries it.
pub fn carry_for_move<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    was: &proto::cache::CacheOwner<'_>,
    now: &proto::cache::CacheOwner<'_>,
    digest: proto::source::SourceDigest,
    old_identity: (u32, u32),
    new_identity: (u32, u32),
) -> MoveCarry
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if was.key == now.key {
        // One directory serves both places. Its claim names the old place
        // and a retry reads it, so nothing is carried and the pagination is
        // rebuilt. Two locators share a key once in a few hundred million.
        return MoveCarry {
            place: Ok(false),
            pagination: Ok(None),
        };
    }
    let place = carry_position(root, was, now, digest, None);
    let pagination = carry_pagination(root, was, now, digest, old_identity, new_identity);
    MoveCarry { place, pagination }
}

// ---------------------------------------------------------------------------
// Pagination follows a proven move
// ---------------------------------------------------------------------------

/// `<key>.MVD`, a zero-length file written in the departed directory before
/// any entry moves out, naming the destination key. A reclaim that finds it
/// unlinks names still sharing a chain with the destination, not frees them.
const FORWARD_MARKER_EXT: &str = "MVD";
/// `<key>.LNK`, the mirror in the destination, naming the departed key, so
/// a sweep resolves the same twins whichever directory it reaches first.
const BACK_MARKER_EXT: &str = "LNK";

/// The book-level files a carry moves, in order, the index last: it makes a
/// set present, so a cut before it leaves nothing to load. A cut decode's
/// spool (`SPOOL.TMP`) and a cover sidecar (`COVER.BIN`) are not carried.
/// The departed directory's reclaim frees them.
const CARRIED_FILES: [&str; 6] = [
    CACHE_CONTENT_FILE,
    CACHE_TOC_FILE,
    proto::image::index::IMAGE_INDEX_FILE,
    proto::image::pack::LANDSCAPE_PACK_FILE,
    proto::image::pack::PORTRAIT_PACK_FILE,
    CACHE_BOOK_FILE,
];

/// Names older firmware carried and this one leaves behind. A carry it left
/// cut can hold one under both keys on one chain, so every path that settles
/// a cut carry still unlinks it. Those paths run only under a marker, so a
/// clean carry spends nothing on it.
const LEGACY_CARRIED_FILES: [&str; 1] = [CACHE_COVER_FILE];

/// What one proven move did for the pagination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CarriedPagination {
    /// Entries moved by rewriting their directory entry.
    pub moved: u16,
    /// Names unlinked because the destination already held the chain, after
    /// a carry was cut between a move's two writes.
    pub unlinked: u16,
    /// Headers rewritten in place from the old place's identity to the new.
    pub restamped: u16,
    /// Old firmware's section files freed rather than carried.
    pub reclaimed: u16,
}

/// Which header a carried file opens with. Each binds the file to its
/// place's `(source_hash, source_size)`, so a carry rewrites it in place.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StampedHeader {
    Book,
    Section,
    Content,
    Toc,
}

/// The largest of the four headers, and the read and write buffer for all.
const MAX_STAMPED_HEADER: usize = 56;
const _: () = assert!(BOOK_V2_HEADER_BYTES <= MAX_STAMPED_HEADER);
const _: () = assert!(SECTION_V2_HEADER_BYTES <= MAX_STAMPED_HEADER);
const _: () = assert!(CONTENT_HEADER_BYTES <= MAX_STAMPED_HEADER);
const _: () = assert!(TOC_FILE_HEADER_BYTES <= MAX_STAMPED_HEADER);

impl StampedHeader {
    const fn len(self) -> usize {
        match self {
            StampedHeader::Book => BOOK_V2_HEADER_BYTES,
            StampedHeader::Section => SECTION_V2_HEADER_BYTES,
            StampedHeader::Content => CONTENT_HEADER_BYTES,
            StampedHeader::Toc => TOC_FILE_HEADER_BYTES,
        }
    }

    /// The identity the header carries, or `None` for bytes that are not
    /// this header.
    fn identity(self, bytes: &[u8]) -> Option<(u32, u32)> {
        match self {
            StampedHeader::Book => decode_book_v2_header(bytes)
                .ok()
                .map(|h| (h.source_hash, h.source_size)),
            StampedHeader::Section => decode_section_v2_header(bytes)
                .ok()
                .map(|h| (h.source_hash, h.source_size)),
            StampedHeader::Content => proto::cache::decode_content_header(bytes)
                .ok()
                .map(|h| (h.source_hash, h.source_size)),
            StampedHeader::Toc => decode_toc_file_header(bytes)
                .ok()
                .map(|h| (h.source_hash, h.source_size)),
        }
    }

    /// The same header with `identity` in place of the one it carried.
    fn with_identity(self, bytes: &[u8], identity: (u32, u32), out: &mut [u8]) -> Option<()> {
        match self {
            StampedHeader::Book => {
                let mut header = decode_book_v2_header(bytes).ok()?;
                header.source_hash = identity.0;
                header.source_size = identity.1;
                encode_book_v2_header(header, out).ok()?;
            }
            StampedHeader::Section => {
                let mut header = decode_section_v2_header(bytes).ok()?;
                header.source_hash = identity.0;
                header.source_size = identity.1;
                encode_section_v2_header(header, out).ok()?;
            }
            StampedHeader::Content => {
                let mut header = proto::cache::decode_content_header(bytes).ok()?;
                header.source_hash = identity.0;
                header.source_size = identity.1;
                encode_content_header(header, out).ok()?;
            }
            StampedHeader::Toc => {
                let mut header = decode_toc_file_header(bytes).ok()?;
                header.source_hash = identity.0;
                header.source_size = identity.1;
                encode_toc_file_header(header, out).ok()?;
            }
        }
        Some(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stamp {
    Restamped,
    Left,
}

/// Rewrite one file's header to `new`, in place, in one sector write.
///
/// The caller holds the destination's back marker, so any header here not
/// bound to `new` is this carry's to re-bind, including one torn into a mix
/// of both hashes. Only the size is checked, since a move does not change it.
/// Missing, short, undecodable or already re-bound files are left alone.
fn restamp_file<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    dir: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
    header: StampedHeader,
    new: (u32, u32),
) -> Result<Stamp, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = match dir.open_file_in_dir(name, Mode::ReadWriteAppend) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(Stamp::Left),
        Err(_) => return Err(()),
    };
    let len = header.len();
    if (file.length() as usize) < len {
        return Ok(Stamp::Left);
    }
    let mut bytes = [0u8; MAX_STAMPED_HEADER];
    file.seek_from_start(0).map_err(|_| ())?;
    read_exact_file(&file, &mut bytes[..len])?;
    let Some(identity) = header.identity(&bytes[..len]) else {
        return Ok(Stamp::Left);
    };
    if identity == new || identity.1 != new.1 {
        return Ok(Stamp::Left);
    }
    let mut out = [0u8; MAX_STAMPED_HEADER];
    header
        .with_identity(&bytes[..len], new, &mut out[..len])
        .ok_or(())?;
    file.seek_from_start(0).map_err(|_| ())?;
    file.write(&out[..len]).map_err(|_| ())?;
    file.close().map_err(|_| ())?;
    Ok(Stamp::Restamped)
}

/// Re-bind every carried header under `to` to `new`: sections, then content
/// and chapter list, then the index last, so the index vouches only for
/// re-bound sections. Stops at the first failed write, which a retry
/// finishes. The caller holds the back marker; see [`restamp_file`].
fn restamp_carried<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    to: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    new: (u32, u32),
    counts: &mut CarriedPagination,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match to.open_dir(CACHE_SECTIONS_DIR) {
        Ok(sections) => {
            // Names stay in the listing, so each pass skips what it did.
            let mut done = 0usize;
            let mut finished = false;
            for _ in 0..SECTION_CARRY_PASSES {
                let mut names = heapless::Vec::new();
                let _ = section_names(&sections, done, &mut names)?;
                if names.is_empty() {
                    finished = true;
                    break;
                }
                for name in &names {
                    if restamp_file(&sections, name.as_str(), StampedHeader::Section, new)?
                        == Stamp::Restamped
                    {
                        counts.restamped = counts.restamped.saturating_add(1);
                    }
                }
                done += names.len();
            }
            if !finished {
                return Err(());
            }
        }
        Err(embedded_sdmmc::Error::NotFound) => {}
        Err(_) => return Err(()),
    }
    for (name, header) in [
        (CACHE_CONTENT_FILE, StampedHeader::Content),
        (CACHE_TOC_FILE, StampedHeader::Toc),
    ] {
        if restamp_file(to, name, header, new)? == Stamp::Restamped {
            counts.restamped = counts.restamped.saturating_add(1);
        }
    }
    if restamp_image_index(to, new)? == Stamp::Restamped {
        counts.restamped = counts.restamped.saturating_add(1);
    }
    if restamp_file(to, CACHE_BOOK_FILE, StampedHeader::Book, new)? == Stamp::Restamped {
        counts.restamped = counts.restamped.saturating_add(1);
    }
    Ok(())
}

/// [`restamp_file`] for the image index, whose header carries a checksum
/// over its fan-out as well: `proto::image::index::restamp_image_index`
/// reads both back and writes the header once. A move does not change the
/// page boxes its decodes are fitted to, so the header keeps its own.
fn restamp_image_index<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    to: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    new: (u32, u32),
) -> Result<Stamp, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file =
        match to.open_file_in_dir(proto::image::index::IMAGE_INDEX_FILE, Mode::ReadWriteAppend) {
            Ok(file) => file,
            Err(embedded_sdmmc::Error::NotFound) => return Ok(Stamp::Left),
            Err(_) => return Err(()),
        };
    let key = image_index_key(new);
    let restamped = match proto::image::index::restamp_image_index(&mut IndexFile(&file), &key) {
        Ok(restamped) => restamped,
        Err(proto::image::index::IndexError::Io) => return Err(()),
        Err(_) => false,
    };
    file.close().map_err(|_| ())?;
    Ok(if restamped {
        Stamp::Restamped
    } else {
        Stamp::Left
    })
}

/// What an image index must match: the book, and the page boxes images are
/// fitted to, so decodes for other boxes are never trusted.
pub fn image_index_key(source: (u32, u32)) -> proto::image::index::ImageIndexKey {
    let size = |page_box: ui::reading::PageBox| {
        (
            (page_box.right - page_box.left).max(0) as u16,
            (page_box.bottom - page_box.top).max(0) as u16,
        )
    };
    proto::image::index::ImageIndexKey {
        source_hash: source.0,
        source_size: source.1,
        landscape_box: size(ui::reading::PageBox::LANDSCAPE),
        portrait_box: size(ui::reading::PageBox::PORTRAIT),
    }
}

/// `IMAGES.BIN` as the index reads and writes it: exact reads and writes
/// at byte offsets in an open file.
pub struct IndexFile<
    'f,
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(pub &'f File<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>)
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource;

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    proto::image::index::IndexIo for IndexFile<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    type Error = ();

    fn read_at(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), ()> {
        self.0.seek_from_start(offset).map_err(|_| ())?;
        read_exact_file(self.0, buf)
    }

    fn write_at(&mut self, offset: u32, buf: &[u8]) -> Result<(), ()> {
        self.0.seek_from_start(offset).map_err(|_| ())?;
        self.0.write(buf).map_err(|_| ())
    }
}

/// Outcome of applying or discarding a staged `IMGREF.TMP` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefitStageRecovery {
    /// No stage stood, or an invalid/foreign stage was discarded and removed.
    Clear,
    /// A valid stage was replayed into `IMAGES.BIN`, old packs were
    /// reclaimed, and `IMGREF.TMP` was removed. Carries the entry count.
    Recovered(u16),
    /// Stopped because `stop()` fired before touching the card.
    Stopped,
    /// Card I/O failure, undersized buffer, or failed removal of
    /// `IMGREF.TMP`; `IMGREF.TMP` remains on disk for retry.
    Fault,
}

/// Applies or discards any staged `IMGREF.TMP` left by an interrupted refit
/// inside `dir`. Never returns `Clear` or `Recovered` while `IMGREF.TMP`
/// remains on the card, so a later decode cannot write into a pack the next
/// open would delete.
#[inline(never)]
pub fn recover_image_refit_stage<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    dir: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    index: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source: (u32, u32),
    buf: &mut [u8],
    stop: &dyn Fn() -> bool,
) -> RefitStageRecovery
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use proto::image::index::{
        open_image_index, validate_refit_stage, IndexIo, IMAGE_REFIT_BYTES, IMAGE_REFIT_FILE,
        IMAGE_REFIT_SECTOR_BYTES,
    };
    let stage_file = match dir.open_file_in_dir(IMAGE_REFIT_FILE, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return RefitStageRecovery::Clear,
        Err(_) => return RefitStageRecovery::Fault,
    };
    if stop() {
        return RefitStageRecovery::Stopped;
    }
    let stage_len = stage_file.length();
    let staged = if stage_len == IMAGE_REFIT_BYTES as u32 {
        let Some(stage) = buf.get_mut(..IMAGE_REFIT_BYTES) else {
            return RefitStageRecovery::Fault;
        };
        // A transient read failure does not prove the stage is invalid: leave
        // it for the next open instead of discarding recovery evidence.
        if read_exact_file(&stage_file, stage).is_err() {
            return RefitStageRecovery::Fault;
        }
        validate_refit_stage(stage, source, index.length()).ok()
    } else {
        None
    };
    drop(stage_file);
    if let Some(staged_header) = staged {
        let Some(sector) = buf.get(..IMAGE_REFIT_SECTOR_BYTES) else {
            return RefitStageRecovery::Fault;
        };
        if IndexFile(index).write_at(0, sector).is_err() {
            return RefitStageRecovery::Fault;
        }
        if open_image_index(&mut IndexFile(index), &staged_header.key).is_err() {
            return RefitStageRecovery::Fault;
        }
        for name in [
            proto::image::pack::LANDSCAPE_PACK_FILE,
            proto::image::pack::PORTRAIT_PACK_FILE,
        ] {
            let _ = upload_store::remove_file_reclaiming_clusters(dir, name);
        }
    }
    if upload_store::remove_file_reclaiming_clusters(dir, IMAGE_REFIT_FILE)
        == upload_store::RemoveStatus::Failed
    {
        return RefitStageRecovery::Fault;
    }
    match staged {
        Some(staged_header) => RefitStageRecovery::Recovered(staged_header.entry_count),
        None => RefitStageRecovery::Clear,
    }
}

/// Recovers or discards any staged `IMGREF.TMP` in `from` under
/// `old_identity` before carrying `IMAGES.BIN` out of `from`.
#[inline(never)]
fn recover_refit_stage_for_carry<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    from: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    old_identity: (u32, u32),
) -> Result<(), ClaimDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use proto::image::index::{IMAGE_INDEX_FILE, IMAGE_REFIT_BYTES, IMAGE_REFIT_FILE};
    match from.find_directory_entry(IMAGE_REFIT_FILE) {
        Ok(_) => {}
        Err(embedded_sdmmc::Error::NotFound) => return Ok(()),
        Err(_) => return Err(ClaimDenied::Fault),
    }
    let index_file = match from.open_file_in_dir(IMAGE_INDEX_FILE, Mode::ReadWriteAppend) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => {
            return if upload_store::remove_file_reclaiming_clusters(from, IMAGE_REFIT_FILE)
                == upload_store::RemoveStatus::Failed
            {
                Err(ClaimDenied::Fault)
            } else {
                Ok(())
            };
        }
        Err(_) => return Err(ClaimDenied::Fault),
    };
    let mut buf = [0u8; IMAGE_REFIT_BYTES];
    match recover_image_refit_stage(from, &index_file, old_identity, &mut buf, &|| false) {
        RefitStageRecovery::Clear | RefitStageRecovery::Recovered(_) => {
            index_file.close().map_err(|_| ClaimDenied::Fault)?;
            Ok(())
        }
        RefitStageRecovery::Stopped | RefitStageRecovery::Fault => Err(ClaimDenied::Fault),
    }
}

/// The index slots of the images page `page` of `section` shows, read from
/// its section file without loading it into the store, which keeps the
/// page on screen: the header, the page's record, its block records, the
/// head of each image block's token, and the text of each line holding
/// images (a few dozen bytes at a time), a few small reads in all. For the
/// pages near the reader's that the store does not hold. A section laid
/// out for other settings (its page records would not be this layout's),
/// or one that does not add up, lists nothing; the request for the page
/// still decodes what it shows. `visit` returning false stops the list.
pub fn read_section_page_images<D, T, const ND: usize, const NF: usize, const NV: usize>(
    book_dir: &Directory<'_, D, T, ND, NF, NV>,
    source_identity: (u32, u32),
    library: &ReaderStore,
    section: BookV2SectionRecord,
    page: u32,
    mut visit: impl FnMut(u16) -> bool,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(sections) = book_dir.open_dir(CACHE_SECTIONS_DIR) else {
        return false;
    };
    let mut name = String::<CACHE_SECTION_FILE_BYTES>::new();
    section_file_name(library.layout_key(), section.section, &mut name);
    let Ok(file) = sections.open_file_in_dir(name.as_str(), Mode::ReadOnly) else {
        return false;
    };
    let mut header_bytes = [0u8; SECTION_V2_HEADER_BYTES];
    if read_exact_file(&file, &mut header_bytes).is_err() {
        return false;
    }
    let Ok(header) = decode_section_v2_header(&header_bytes) else {
        return false;
    };
    let expected = layout::reader_layout_config(library.type_settings(), library.portrait());
    let Some(local) = page
        .checked_sub(section.start_page)
        .filter(|&local| local < u32::from(header.page_count))
    else {
        return false;
    };
    if header.source_hash != source_identity.0
        || header.source_size != source_identity.1
        || header.spine != section.spine
        || header.custom_font_identity != library.custom_font_identity()
        || header.font_config != expected
    {
        return false;
    }
    // The file: header, page records, page anchors, block records, block
    // anchors, a flag byte per block, then the text.
    let pages_at = SECTION_V2_HEADER_BYTES as u32;
    let blocks_at =
        pages_at + u32::from(header.page_count) * (PAGE_RECORD_BYTES + BLOCK_ANCHOR_BYTES) as u32;
    let text_at = blocks_at
        + u32::from(header.block_count) * (BLOCK_RECORD_BYTES + BLOCK_ANCHOR_BYTES + 1) as u32;
    let mut stage = [0u8; RECORD_STAGE_BYTES];
    let page_record = &mut stage[..PAGE_RECORD_BYTES];
    if file
        .seek_from_start(pages_at + local * PAGE_RECORD_BYTES as u32)
        .is_err()
        || read_exact_file(&file, page_record).is_err()
    {
        return false;
    }
    let Ok(page_record) = decode_page(page_record) else {
        return false;
    };
    let first = u32::from(page_record.first_block);
    let end = first + u32::from(page_record.block_count);
    if end > u32::from(header.block_count) {
        return false;
    }
    let per_batch = (RECORD_STAGE_BYTES / BLOCK_RECORD_BYTES) as u32;
    let mut block = first;
    while block < end {
        let count = (end - block).min(per_batch);
        let records = &mut stage[..count as usize * BLOCK_RECORD_BYTES];
        if file
            .seek_from_start(blocks_at + block * BLOCK_RECORD_BYTES as u32)
            .is_err()
            || read_exact_file(&file, records).is_err()
        {
            return false;
        }
        for bytes in records.as_chunks::<BLOCK_RECORD_BYTES>().0 {
            let Ok(record) = decode_block(bytes) else {
                return false;
            };
            if record.has_inline_images() {
                match visit_line_images(&file, text_at, header.text_bytes, record, &mut visit) {
                    Some(true) => continue,
                    Some(false) => return true,
                    None => return false,
                }
            }
            let head_end = record
                .text_offset
                .checked_add(proto::image::token::IMAGE_TOKEN_HEAD_BYTES as u32);
            let head_at = text_at.checked_add(record.text_offset);
            let (true, Some(head_at)) = (
                record.is_image() && head_end.is_some_and(|end| end <= header.text_bytes),
                head_at,
            ) else {
                continue;
            };
            let mut head = [0u8; proto::image::token::IMAGE_TOKEN_HEAD_BYTES];
            if file.seek_from_start(head_at).is_err() || read_exact_file(&file, &mut head).is_err()
            {
                return false;
            }
            let token = core::str::from_utf8(&head)
                .ok()
                .and_then(proto::image::token::decode_image_token);
            if let Some(token) = token {
                if !visit(token.slot) {
                    return true;
                }
            }
        }
        block += count;
    }
    true
}

/// Calls `visit` with the slot of each image inside a line of a section
/// file whose text starts at `text_at` (`text_bytes` long), reading the
/// line a few dozen bytes at a time. `Some(false)` when `visit` stopped,
/// `None` when the line does not lie inside the text or a read fails.
fn visit_line_images<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    text_at: u32,
    text_bytes: u32,
    record: proto::cache::BlockRecord,
    visit: &mut impl FnMut(u16) -> bool,
) -> Option<bool>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use proto::image::token::{inline_image_token_at, INLINE_IMAGE_TOKEN_BYTES};
    const PIECE: usize = 64;
    let end = record.text_offset.checked_add(u32::from(record.text_len))?;
    if end > text_bytes {
        return None;
    }
    let mut piece = [0u8; PIECE];
    let mut at = record.text_offset;
    while at < end {
        let len = (end - at).min(PIECE as u32) as usize;
        let bytes = &mut piece[..len];
        file.seek_from_start(text_at.checked_add(at)?).ok()?;
        read_exact_file(file, bytes).ok()?;
        // Read on from where a token could still begin, so one cut by the
        // piece's end is read whole with the next.
        let last = end - at <= PIECE as u32;
        let scan = if last {
            len
        } else {
            len.saturating_sub(INLINE_IMAGE_TOKEN_BYTES - 1).max(1)
        };
        let mut index = 0;
        let mut next = scan;
        while index < scan {
            match inline_image_token_at(&bytes[index..]) {
                Some(token) => {
                    if !visit(token.slot) {
                        return Some(false);
                    }
                    index += INLINE_IMAGE_TOKEN_BYTES;
                    next = next.max(index);
                }
                None => index += 1,
            }
        }
        at += next as u32;
    }
    Some(true)
}

enum MarkerRead {
    Present(String<{ proto::cache::CACHE_KEY_BYTES }>),
    Absent,
    /// The card would not answer, or the directory holds more than one
    /// marker of this kind. A reclaim that meets this must free nothing.
    Fault,
}

/// `<key>.<ext>`, or `None` for a key that is not an 8.3 basename.
fn marker_name(key: &str, ext: &str) -> Option<String<SHORT_NAME_BYTES>> {
    if key.is_empty() || key.len() > 8 || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let mut name = String::new();
    name.push_str(key).ok()?;
    name.push('.').ok()?;
    name.push_str(ext).ok()?;
    Some(name)
}

/// Read the marker of one kind in an open book directory, from its listing.
fn read_marker<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    ext: &str,
) -> MarkerRead
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    let mut found: Option<String<{ proto::cache::CACHE_KEY_BYTES }>> = None;
    let mut ambiguous = false;
    let walked = book.iterate_dir(|entry| {
        if entry.attributes.is_directory() {
            return ControlFlow::Continue(());
        }
        let mut name = String::<SHORT_NAME_BYTES>::new();
        if write!(name, "{}", entry.name).is_err() {
            return ControlFlow::Continue(());
        }
        let Some((base, extension)) = name.as_str().rsplit_once('.') else {
            return ControlFlow::Continue(());
        };
        if extension != ext || base.is_empty() {
            return ControlFlow::Continue(());
        }
        let mut key = String::new();
        if key.push_str(base).is_err() || found.is_some() {
            ambiguous = true;
            return ControlFlow::Break(());
        }
        found = Some(key);
        ControlFlow::Continue(())
    });
    if walked.is_err() || ambiguous {
        return MarkerRead::Fault;
    }
    match found {
        Some(key) => MarkerRead::Present(key),
        None => MarkerRead::Absent,
    }
}

/// Write the marker of one kind naming `key`, and read it back. A marker
/// already naming `key` is left alone, which is what a retry finds; one
/// naming another key is refused, since the caller settles that first.
fn write_marker<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    ext: &str,
    key: &str,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match read_marker(book, ext) {
        MarkerRead::Present(stored) if stored.as_str() == key => return Ok(()),
        MarkerRead::Absent => {}
        MarkerRead::Present(_) | MarkerRead::Fault => return Err(()),
    }
    let name = marker_name(key, ext).ok_or(())?;
    {
        let file = book
            .open_file_in_dir(name.as_str(), Mode::ReadWriteCreate)
            .map_err(|_| ())?;
        file.close().map_err(|_| ())?;
    }
    match read_marker(book, ext) {
        MarkerRead::Present(stored) if stored.as_str() == key => Ok(()),
        _ => Err(()),
    }
}

/// Remove a marker, one directory entry. A missing marker is success.
fn remove_marker<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    ext: &str,
    key: &str,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let name = marker_name(key, ext).ok_or(())?;
    match book.delete_entry_in_dir(name.as_str()) {
        Ok(()) | Err(embedded_sdmmc::Error::NotFound) => Ok(()),
        Err(_) => Err(()),
    }
}

/// Take away whichever marker of one kind the directory holds.
fn remove_any_marker<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    ext: &str,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match read_marker(book, ext) {
        MarkerRead::Present(key) => remove_marker(book, ext, key.as_str()),
        MarkerRead::Absent => Ok(()),
        MarkerRead::Fault => Err(()),
    }
}

/// Open `READER/CACHE2/<key>` with one handle. `Ok(None)` is a directory that
/// is not there.
fn open_book_dir_by_key<
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'v Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> Result<Option<Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut dir = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(None),
        Err(_) => return Err(()),
    };
    for step in [CACHE_V2_DIR, key] {
        match dir.change_dir(step) {
            Ok(()) => {}
            Err(embedded_sdmmc::Error::NotFound) => return Ok(None),
            Err(_) => return Err(()),
        }
    }
    Ok(Some(dir))
}

/// What became of one name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryFate {
    Moved,
    Unlinked,
    Absent,
}

/// Move `name` from `from` to `to` by directory entry. If `to` already holds
/// it on the same chain, a cut move is finished by unlinking the `from` name.
/// A name in `to` on another chain is refused.
fn move_or_unlink<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    from: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    to: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> Result<EntryFate, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match from.move_file_in_dir(name, to, name) {
        Ok(()) => Ok(EntryFate::Moved),
        Err(embedded_sdmmc::Error::NotFound) => Ok(EntryFate::Absent),
        Err(embedded_sdmmc::Error::FileAlreadyExists) => {
            if unlink_if_twin(from, to, name)? {
                Ok(EntryFate::Unlinked)
            } else {
                Err(())
            }
        }
        Err(_) => Err(()),
    }
}

/// One listing batch fits one batched move.
const _: () = assert!(SECTION_SWEEP_BATCH <= embedded_sdmmc::MAX_MOVE_BATCH);

/// [`move_or_unlink`] for a set of names in one batched move: a fixed number
/// of directory walks for the set, not six per name. Every link lands before
/// any unlink, so a cut leaves twins the markers resolve. A name `to` holds on
/// another chain is refused after the rest have moved.
fn move_or_unlink_batch<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    from: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    to: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    names: &[&str],
    counts: &mut CarriedPagination,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let fates = from.move_files_in_dir(to, names).map_err(|_| ())?;
    for (name, fate) in names.iter().zip(fates) {
        match fate {
            embedded_sdmmc::MoveFate::Moved => counts.moved = counts.moved.saturating_add(1),
            embedded_sdmmc::MoveFate::NotFound => {}
            embedded_sdmmc::MoveFate::AlreadyExists => {
                if !unlink_if_twin(from, to, name)? {
                    return Err(());
                }
                counts.unlinked = counts.unlinked.saturating_add(1);
            }
        }
    }
    Ok(())
}

/// Unlink `name` from `dir` when `other` holds it on the same chain, so the
/// chain keeps one name. `Ok(false)` means `other` lacks it or has its own chain.
fn unlink_if_twin<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    dir: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    other: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> Result<bool, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let ours = match dir.find_directory_entry(name) {
        Ok(entry) => entry,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(false),
        Err(_) => return Err(()),
    };
    let theirs = match other.find_directory_entry(name) {
        Ok(entry) => entry,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(false),
        Err(_) => return Err(()),
    };
    if ours.attributes.is_directory() || theirs.attributes.is_directory() {
        return Err(());
    }
    if ours.cluster != theirs.cluster {
        return Ok(false);
    }
    // The other name still owns this cluster chain; never reclaim it.
    dir.unlink_entry_in_dir(name).map_err(|_| ())?;
    Ok(true)
}

/// List the files in an open `SECTIONS/` directory, `skip` entries in and at
/// most one batch. `Ok(true)` when something in the pass could not be named
/// or was a directory; the caller decides whether that blocks it.
fn section_names<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    sections: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    skip: usize,
    names: &mut heapless::Vec<String<SHORT_NAME_BYTES>, SECTION_SWEEP_BATCH>,
) -> Result<bool, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    let mut seen = 0usize;
    let mut blocked = false;
    sections
        .iterate_dir(|entry| {
            let mut name = String::<SHORT_NAME_BYTES>::new();
            if write!(name, "{}", entry.name).is_err() {
                blocked = true;
                return ControlFlow::Continue(());
            }
            if name.as_str() == "." || name.as_str() == ".." {
                return ControlFlow::Continue(());
            }
            if entry.attributes.is_directory() {
                blocked = true;
                return ControlFlow::Continue(());
            }
            if seen < skip {
                seen += 1;
                return ControlFlow::Continue(());
            }
            if names.push(name).is_err() {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        })
        .map_err(|_| ())?;
    Ok(blocked)
}

/// Every section file a `SECTIONS/` directory can hold: a full book under
/// each resident layout, plus every old firmware name the sweeps free, which
/// no layout counts. A sweep over the whole directory budgets its passes on
/// this; one over a single layout's names on `MAX_BOOK_SECTIONS` alone.
const MAX_SECTION_DIR_FILES: usize =
    MAX_BOOK_SECTIONS * MAX_RESIDENT_LAYOUTS + proto::cache::MAX_LEGACY_SECTION_FILES;

/// Passes enough to list every section file a directory can hold, plus one
/// that proves it came back empty rather than ran out of budget.
const SECTION_CARRY_PASSES: usize = MAX_SECTION_DIR_FILES.div_ceil(SECTION_SWEEP_BATCH) + 1;

/// Move every section file from `from` to `to`, a listing batch at a time,
/// finishing any cut earlier. Returns what it did, or refuses on the first
/// batch holding a name it could not settle, leaving later batches where
/// they are for the retry or the sweep.
fn carry_sections<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    from: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    to: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    counts: &mut CarriedPagination,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    for _ in 0..SECTION_CARRY_PASSES {
        let mut names = heapless::Vec::new();
        // Settled names leave the listing, so each pass starts at the front.
        // The bound stops a name that will not go.
        let blocked = section_names(from, 0, &mut names)?;
        if names.is_empty() {
            return if blocked { Err(()) } else { Ok(()) };
        }
        // Old firmware's files are freed one by one; the rest move in one
        // batch.
        let mut refs: heapless::Vec<&str, SECTION_SWEEP_BATCH> = heapless::Vec::new();
        for name in &names {
            if proto::cache::is_legacy_section_file(name.as_str()) {
                if reclaim_legacy_section(from, to, name.as_str())? {
                    counts.reclaimed = counts.reclaimed.saturating_add(1);
                } else {
                    counts.unlinked = counts.unlinked.saturating_add(1);
                }
            } else {
                // `names` and `refs` share the batch capacity.
                refs.push(name.as_str())
                    .expect("a listing batch holds at most one move batch of names");
            }
        }
        if !refs.is_empty() {
            move_or_unlink_batch(from, to, &refs, counts)?;
        }
    }
    Err(())
}

/// Free an old firmware section file instead of carrying it. Nothing loads
/// it, so moving it only spends a directory write per name.
///
/// Claiming `to` settled any earlier carry, so no chain here should be shared.
/// If one is, the name is unlinked and `Ok(false)` returned; `to`'s next prune
/// frees the chain.
fn reclaim_legacy_section<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    from: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    to: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> Result<bool, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if unlink_if_twin(from, to, name)? {
        return Ok(false);
    }
    match upload_store::remove_file_reclaiming_clusters(from, name) {
        upload_store::RemoveStatus::Failed => Err(()),
        _ => Ok(true),
    }
}

/// Settle any unsettled carry before a writer gets this directory, since a
/// build truncates files and would free chains the other side still names.
/// Shared names are unlinked from the other side and both markers removed.
/// A card that will not answer refuses the writer.
fn settle_markers_for_writer<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner_key: &str,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    for (ext, mirror) in [
        (BACK_MARKER_EXT, FORWARD_MARKER_EXT),
        (FORWARD_MARKER_EXT, BACK_MARKER_EXT),
    ] {
        match read_marker(book, ext) {
            MarkerRead::Present(other) => {
                match open_book_dir_by_key(root, other.as_str()) {
                    Ok(Some(other_dir)) => {
                        if !unlink_twins_against(root, &other_dir, owner_key) {
                            return Err(());
                        }
                        remove_marker(&other_dir, mirror, owner_key)?;
                    }
                    Ok(None) => {}
                    Err(()) => return Err(()),
                }
                remove_marker(book, ext, other.as_str())?;
            }
            MarkerRead::Absent => {}
            MarkerRead::Fault => return Err(()),
        }
    }
    Ok(())
}

/// Unlink every name in `book` whose chain the directory at `other_key` also
/// names, leaving names that own their chains. False if the card would not
/// answer for every name, in which case nothing may be reclaimed.
fn unlink_twins_against<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    other_key: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let other = match open_book_dir_by_key(root, other_key) {
        // Nothing on the other side: no name here shares a chain with it.
        Ok(None) => return true,
        Ok(Some(other)) => other,
        Err(()) => return false,
    };
    for name in CARRIED_FILES.into_iter().chain(LEGACY_CARRIED_FILES) {
        if unlink_if_twin(book, &other, name).is_err() {
            return false;
        }
    }
    let sections = match book.open_dir(CACHE_SECTIONS_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    let other_sections = match other.open_dir(CACHE_SECTIONS_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    // Kept names stay in the listing, so the next pass skips them.
    let mut kept = 0usize;
    for _ in 0..SECTION_CARRY_PASSES {
        let mut names = heapless::Vec::new();
        let Ok(_) = section_names(&sections, kept, &mut names) else {
            return false;
        };
        if names.is_empty() {
            return true;
        }
        for name in &names {
            match unlink_if_twin(&sections, &other_sections, name.as_str()) {
                Ok(true) => {}
                Ok(false) => kept += 1,
                Err(()) => return false,
            }
        }
    }
    false
}

/// Move a book's pagination from its old cache key to its new one, after
/// the scan has proved the move. Files move by directory entry, index last,
/// then each header is re-bound from `old_identity` to `new_identity`.
///
/// The destination is claimed first with `confirmed` as its evidence, and
/// each directory holds a marker naming the other until the carry settles.
/// The departed claim is left alone because a retry reads it. `Ok(None)`
/// means no cache, or a claim that is not this book's.
pub fn carry_pagination<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    was: &proto::cache::CacheOwner<'_>,
    now: &proto::cache::CacheOwner<'_>,
    confirmed: proto::source::SourceDigest,
    old_identity: (u32, u32),
    new_identity: (u32, u32),
) -> Result<Option<CarriedPagination>, ClaimDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if was.key == now.key {
        return Ok(None);
    }
    // A move keeps the size. A mismatch is not a move, and re-binding would
    // claim another book's files.
    if old_identity.1 != new_identity.1 {
        return Err(ClaimDenied::Fault);
    }
    let from = match open_book_dir_by_key(root, was.key) {
        Ok(Some(dir)) => dir,
        Ok(None) => return Ok(None),
        Err(()) => return Err(ClaimDenied::Fault),
    };
    match book_dir_claim(&from, was) {
        ClaimState::MineActive | ClaimState::MineReleased => {}
        // Not this book's files to move, or nobody's that can be proved.
        ClaimState::OtherActive | ClaimState::OtherReleased | ClaimState::Unclaimed => {
            return Ok(None);
        }
        ClaimState::Fault => return Err(ClaimDenied::Fault),
    }
    let resumed = match read_marker(&from, FORWARD_MARKER_EXT) {
        MarkerRead::Absent => false,
        MarkerRead::Present(key) if key.as_str() == now.key => true,
        // A cut carry to another key, then a second move. Settle the names
        // shared with that earlier destination and let this book rebuild.
        MarkerRead::Present(key) => {
            if !unlink_twins_against(root, &from, key.as_str())
                || remove_marker(&from, FORWARD_MARKER_EXT, key.as_str()).is_err()
            {
                return Err(ClaimDenied::Fault);
            }
            return Ok(None);
        }
        MarkerRead::Fault => return Err(ClaimDenied::Fault),
    };
    // The carry being finished may be older firmware's, which moved names
    // this one does not. Unlink any still shared before the markers go.
    if resumed {
        match open_book_dir_by_key(root, now.key) {
            Ok(Some(to)) => {
                for name in LEGACY_CARRIED_FILES {
                    unlink_if_twin(&from, &to, name).map_err(|_| ClaimDenied::Fault)?;
                }
            }
            Ok(None) => {}
            Err(()) => return Err(ClaimDenied::Fault),
        }
    }
    // This directory was the destination of an unsettled carry. Unlink the
    // shared names from that earlier directory first, or the new key would
    // share chains with it and no marker would join them.
    match read_marker(&from, BACK_MARKER_EXT) {
        MarkerRead::Absent => {}
        MarkerRead::Present(earlier) => {
            match open_book_dir_by_key(root, earlier.as_str()) {
                Ok(Some(earlier_dir)) => {
                    if !unlink_twins_against(root, &earlier_dir, was.key)
                        || remove_marker(&earlier_dir, FORWARD_MARKER_EXT, was.key).is_err()
                    {
                        return Err(ClaimDenied::Fault);
                    }
                }
                Ok(None) => {}
                Err(()) => return Err(ClaimDenied::Fault),
            }
            if remove_marker(&from, BACK_MARKER_EXT, earlier.as_str()).is_err() {
                return Err(ClaimDenied::Fault);
            }
        }
        MarkerRead::Fault => return Err(ClaimDenied::Fault),
    }
    // Recover or discard any staged image-index refit before moving
    // `IMAGES.BIN` out of `from`, since `IMGREF.TMP` is not carried.
    if !resumed {
        recover_refit_stage_for_carry(&from, old_identity)?;
    }
    let has_sections = match from.open_dir(CACHE_SECTIONS_DIR) {
        Ok(_) => true,
        Err(embedded_sdmmc::Error::NotFound) => false,
        Err(_) => return Err(ClaimDenied::Fault),
    };
    // A card that would not answer must not read as absence, because
    // absence removes the markers.
    let mut has_files = false;
    for name in CARRIED_FILES {
        match from.find_directory_entry(name) {
            Ok(entry) => {
                if !entry.attributes.is_directory() {
                    has_files = true;
                    break;
                }
            }
            Err(embedded_sdmmc::Error::NotFound) => {}
            Err(_) => return Err(ClaimDenied::Fault),
        }
    }
    if !has_sections && !has_files {
        // Nothing left to move. Finish any cut re-binding, then remove the
        // markers.
        let mut counts = CarriedPagination::default();
        if let Some(to) = open_v2_book_dir(root, now) {
            // The back marker authorizes the re-binding, and removing it
            // commits it.
            match read_marker(&to, BACK_MARKER_EXT) {
                MarkerRead::Present(key) if key.as_str() == was.key => {
                    restamp_carried(&to, new_identity, &mut counts)
                        .map_err(|_| ClaimDenied::Fault)?;
                    if remove_marker(&to, BACK_MARKER_EXT, was.key).is_err() {
                        return Err(ClaimDenied::Fault);
                    }
                }
                MarkerRead::Present(_) | MarkerRead::Absent => {}
                MarkerRead::Fault => return Err(ClaimDenied::Fault),
            }
        }
        if remove_marker(&from, FORWARD_MARKER_EXT, now.key).is_err() {
            return Err(ClaimDenied::Fault);
        }
        return Ok((counts.restamped > 0).then_some(counts));
    }

    // Claim the destination first. Adoption empties a stranger's leftovers
    // and keeps this book's own from a cut carry.
    record_cache_evidence(root, now, None, Some(confirmed))?;
    let to = open_v2_book_dir(root, now).ok_or(ClaimDenied::Fault)?;
    match read_marker(&to, BACK_MARKER_EXT) {
        MarkerRead::Absent => {}
        MarkerRead::Present(key) if key.as_str() == was.key => {}
        // An unsettled carry from another source. Settle it first so no
        // chain ends up under three names.
        MarkerRead::Present(key) => {
            if !unlink_twins_against(root, &to, key.as_str())
                || remove_marker(&to, BACK_MARKER_EXT, key.as_str()).is_err()
            {
                return Err(ClaimDenied::Fault);
            }
        }
        MarkerRead::Fault => return Err(ClaimDenied::Fault),
    }
    // Markers before any entry moves, forward then back, each read back.
    if write_marker(&from, FORWARD_MARKER_EXT, now.key).is_err()
        || write_marker(&to, BACK_MARKER_EXT, was.key).is_err()
    {
        return Err(ClaimDenied::Fault);
    }

    let mut counts = CarriedPagination::default();
    if has_sections {
        let from_sections = from
            .open_dir(CACHE_SECTIONS_DIR)
            .map_err(|_| ClaimDenied::Fault)?;
        let to_sections = open_or_make_sections_dir(&to).map_err(|_| ClaimDenied::Fault)?;
        carry_sections(&from_sections, &to_sections, &mut counts)
            .map_err(|_| ClaimDenied::Fault)?;
        drop(to_sections);
        drop(from_sections);
        // Emptied, so it goes with its chain. A refusal leaves an empty
        // directory for the sweep, not cache data.
        let _ = upload_store::remove_dir_reclaiming_clusters(&from, CACHE_SECTIONS_DIR);
    }
    // The index alone and last, after the batch: it makes the set present.
    let [ref rest @ .., index] = CARRIED_FILES;
    move_or_unlink_batch(&from, &to, rest, &mut counts).map_err(|_| ClaimDenied::Fault)?;
    match move_or_unlink(&from, &to, index).map_err(|_| ClaimDenied::Fault)? {
        EntryFate::Moved => counts.moved = counts.moved.saturating_add(1),
        EntryFate::Unlinked => counts.unlinked = counts.unlinked.saturating_add(1),
        EntryFate::Absent => {}
    }
    // Everything is under the new key and bound to the old place. Re-bind
    // it, index last, under the back marker written above.
    restamp_carried(&to, new_identity, &mut counts).map_err(|_| ClaimDenied::Fault)?;
    // Settled. A marker a refused removal leaves behind is taken away by
    // the retry or a later reclaim.
    let _ = remove_marker(&to, BACK_MARKER_EXT, was.key);
    let _ = remove_marker(&from, FORWARD_MARKER_EXT, now.key);
    Ok(Some(counts))
}

/// The position files inside an open book directory.
fn read_position_in<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Option<(u16, u32)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut bytes = [0u8; POSITION_BYTES];
    if read_two_generation(
        book,
        POSITION_GENERATIONS,
        POSITION_DURABLE_MAGIC,
        &mut bytes,
    )
    .found()
    {
        return decode_position(&bytes);
    }
    // Legacy single-file fallback, kept readable so an upgrade resumes at
    // the pre-durable position; the next write lands on the A/B pair.
    let file = book.open_file_in_dir(POSITION_FILE, Mode::ReadOnly).ok()?;
    let len = file.read(&mut bytes).ok()?;
    decode_position(&bytes[..len])
}

pub fn read_position_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Option<(u16, u32)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let cache = cache_root.open_dir(CACHE_V2_DIR).ok()?;
    let book = cache.open_dir(owner.key).ok()?;
    // A directory a twin holds is not this book's, whatever it contains. An
    // unclaimed one is readable: no other book has asserted over it, so the
    // read is as safe as it ever was, and the next write claims it.
    match book_dir_claim(&book, owner) {
        ClaimState::MineActive | ClaimState::MineReleased => read_position_in(&book),
        // Anything else is not provably this book's place. Pre-claim
        // positions have their own explicit path: the legacy-key fallback,
        // whose directories no claim-aware firmware ever wrote.
        _ => None,
    }
}

/// Cache directory names held in RAM at once. The whole listing does not
/// fit: one name per opened book, against a frame that has room for a few
/// dozen.
pub const CACHE_SWEEP_BATCH: usize = 48;

/// Hand a listing to `on_batch` a batch at a time, until it runs out.
///
/// The batching rule over a listing it cannot read, so it can be walked at
/// any size without a card. `collect` fills a batch from a cursor;
/// `survives` says whether a name handed over is still listed.
///
/// The cursor counts entries that survived, not entries handed over: a
/// caller that removes one shortens the listing behind it, and counting
/// what it asked about would step over whatever moved up.
///
/// No cap on batches. Each batch either moves the cursor or shortens the
/// listing, so it ends, given a caller whose additions are finite. A
/// listing that reports an entry gone while still listing it would hand the
/// same names over forever; a batch that neither moved the cursor nor
/// changed its first name is that, and stops.
pub fn walk_in_batches(
    batch: usize,
    mut collect: impl FnMut(usize, usize, &mut heapless::Vec<heapless::String<8>, CACHE_SWEEP_BATCH>),
    mut survives: impl FnMut(&str) -> bool,
    mut on_batch: impl FnMut(&[heapless::String<8>]),
) {
    let batch = batch.clamp(1, CACHE_SWEEP_BATCH);
    let mut handled = 0usize;
    let mut previous_first: Option<heapless::String<8>> = None;
    loop {
        let mut keys: heapless::Vec<heapless::String<8>, CACHE_SWEEP_BATCH> = heapless::Vec::new();
        collect(handled, batch, &mut keys);
        if keys.is_empty() {
            return;
        }
        let full = keys.len() == batch;
        let first = keys[0].clone();
        on_batch(&keys);
        let before = handled;
        handled += keys.iter().filter(|key| survives(key.as_str())).count();
        // Neither moved on, nor moved up.
        if handled == before && previous_first.as_ref() == Some(&first) {
            return;
        }
        previous_first = Some(first);
        if !full {
            return;
        }
    }
}

/// Hand every cache directory name to `on_batch`, a batch at a time.
///
/// The batching rule is [`walk_in_batches`]; this supplies the card.
/// Enumeration restarts from the top for each batch, because embedded-sdmmc
/// forbids opening files while a directory iteration holds the lock and the
/// caller's whole job is opening files.
///
/// `batch` is how many names to hold at once, capped at
/// [`CACHE_SWEEP_BATCH`]. It is a parameter so the rule can be walked at a
/// size that makes the number of batches worth counting.
pub fn for_each_cache_dir<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    batch: usize,
    on_batch: impl FnMut(&[heapless::String<8>]),
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    walk_in_batches(
        batch,
        |skip, want, keys| {
            let Ok(cache_root) = root.open_dir(CACHE_ROOT_DIR) else {
                return;
            };
            let Ok(cache) = cache_root.open_dir(CACHE_V2_DIR) else {
                return;
            };
            let mut seen = 0usize;
            let _ = cache.iterate_dir(|entry| {
                if !entry.attributes.is_directory() {
                    return core::ops::ControlFlow::Continue(());
                }
                let mut name = heapless::String::<8>::new();
                // A name that does not fit would be truncated into a
                // *different* key, and everything downstream would act on
                // whatever that names.
                if write!(name, "{}", entry.name).is_err() {
                    return core::ops::ControlFlow::Continue(());
                }
                if name.is_empty() || name.as_str() == "." || name.as_str() == ".." {
                    return core::ops::ControlFlow::Continue(());
                }
                seen += 1;
                if seen <= skip {
                    return core::ops::ControlFlow::Continue(());
                }
                if keys.push(name).is_err() || keys.len() == want {
                    return core::ops::ControlFlow::Break(());
                }
                core::ops::ControlFlow::Continue(())
            });
        },
        |key| book_dir_exists(root, key),
        on_batch,
    );
}

/// Whether a book's cache directory is still on the card.
///
/// For a caller walking `CACHE2` in batches: a pass that reclaims a
/// directory shortens the listing behind it, and a cursor counting entries
/// has to know by how much or it steps over the ones it has not reached.
pub fn book_dir_exists<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(cache_root) = root.open_dir(CACHE_ROOT_DIR) else {
        return false;
    };
    let Ok(cache) = cache_root.open_dir(CACHE_V2_DIR) else {
        return false;
    };
    cache.open_dir(key).is_ok()
}

/// What a cache directory has to say about holding a reading position.
///
/// Three-valued for the reason every other read here is: a carry that reads
/// "no position" acts by writing one, and the directory it writes into is
/// adopted, which deletes what was already there. Absence and a card that
/// stumbled have to be different answers, or one transient read turns a
/// guard against destroying a place into the thing that destroys it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PositionPresence {
    /// No position files. A carry may write here.
    Absent,
    /// Position files are there. Whether they decode is not the question:
    /// a carry overwrites the bytes either way, so their existence is what
    /// makes this somewhere not to write.
    Present,
    /// The card would not say. Not an answer, and not a licence to write.
    Unreadable,
}

/// Whether a claimed cache directory's owner still exists on the card and
/// still keys to this directory. The file itself is asked, not the catalog:
/// the catalog's 32-bit identities cannot tell a twin from the owner, and
/// the sweep exists to be exact where the hashes cannot be. A book whose
/// size changed keys elsewhere now, so its old directory reads as dead here
/// and retires like any other.
pub fn claimant_place<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    at: proto::library_path::BookRoot,
    locator: &str,
    key: &str,
) -> ClaimantPlace
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // A locator this build cannot parse is one it cannot ever resolve, so
    // waiting for a better answer would keep the directory forever.
    let Ok(path) = proto::library_path::LibraryPath::parse(locator) else {
        return ClaimantPlace::Gone;
    };
    let probed = upload_store::library::with_book_at(root, at, &path, |dir, alias| {
        match dir.open_file_in_dir(alias, Mode::ReadOnly) {
            Ok(file) => FileProbe::Length(file.length()),
            Err(embedded_sdmmc::Error::NotFound) => FileProbe::Absent,
            Err(_) => FileProbe::Unreadable,
        }
    });
    let size = match probed {
        // A component of the path is missing or is not the kind of thing the
        // locator says. The walk answered.
        Ok(None) => return ClaimantPlace::Gone,
        Ok(Some(FileProbe::Absent)) => return ClaimantPlace::Gone,
        Ok(Some(FileProbe::Unreadable)) | Err(_) => return ClaimantPlace::Unreadable,
        Ok(Some(FileProbe::Length(size))) => size,
    };
    let current = proto::cache::cache_key_from(proto::cache::source_hash_at(at, locator, size));
    if current.as_str() == key {
        ClaimantPlace::Live
    } else {
        // The file is there and keys elsewhere now, which is a change the
        // card stated plainly: its size is not what it was.
        ClaimantPlace::Gone
    }
}

/// What one probe of a book file found.
enum FileProbe {
    Length(u32),
    Absent,
    Unreadable,
}

/// Whether a claim's owner is still where the claim says, still with the
/// size that keys it here.
///
/// Three-valued for the reason the claim reads are, and this one is runtime
/// behaviour: the answer decides whether the sweep retires a claim, which
/// ends a book's cache and gives up the place it was keeping. A card that
/// stumbled while opening a book sitting right there would otherwise read as
/// a book that left, and the book would lose its cache to a bad block.
///
/// The distinction outlives the move reconciliation it was built beside. An
/// I/O failure is not evidence that a book departed, whatever the caller
/// goes on to do about a departure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimantPlace {
    /// There, and still keying to this directory.
    Live,
    /// The card answered, and the book is not there or is not this
    /// directory's any more.
    Gone,
    /// A read failed. Not evidence of anything.
    Unreadable,
}

/// Whether a cache directory already holds a reading position, asked of the
/// directory itself rather than of the claim over it.
///
/// The question a carry answers before it writes, since overwriting the
/// generations destroys whatever is in them. A claim says nothing about
/// this: a book is claimed when its cache is built, long before it has a
/// place to remember.
///
/// It reads the generations itself, because the ordinary position read
/// collapses a torn record and a card that stumbled into one absence. A
/// record that arrived whole and invalid counts as absent: nobody can return
/// to it, and treating it as occupied would strand a destination whose own
/// carry tore half way.
pub fn book_dir_position_presence<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> PositionPresence
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // Absence is stated plainly at every level, and a card holding no cache
    // at all holds no position in it.
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return PositionPresence::Absent,
        Err(_) => return PositionPresence::Unreadable,
    };
    let cache = match cache_root.open_dir(CACHE_V2_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return PositionPresence::Absent,
        Err(_) => return PositionPresence::Unreadable,
    };
    let book = match cache.open_dir(key) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return PositionPresence::Absent,
        Err(_) => return PositionPresence::Unreadable,
    };
    // Any generation that holds a place makes this somewhere not to write.
    // Otherwise a card that stumbled outranks a clean absence, because the
    // one thing this must not do is report a place that is there as gone.
    let mut stumbled = false;
    for name in POSITION_GENERATIONS {
        match position_generation_presence(&book, name) {
            PositionPresence::Present => return PositionPresence::Present,
            PositionPresence::Unreadable => stumbled = true,
            PositionPresence::Absent => {}
        }
    }
    // The legacy single file counts: it is a place a reader left, and the
    // carry's adoption removes it with the rest.
    match legacy_position_presence(&book) {
        PositionPresence::Present => return PositionPresence::Present,
        PositionPresence::Unreadable => stumbled = true,
        PositionPresence::Absent => {}
    }
    if stumbled {
        PositionPresence::Unreadable
    } else {
        PositionPresence::Absent
    }
}

/// One durable generation, answered three ways.
///
/// Mirrors [`read_generation_file`] rather than calling it, because that
/// path deliberately reports only whether it came back with a record, and
/// the whole question here is which kind of nothing it came back with.
///
/// A file whose length is wrong or whose checksum fails reads as `Absent`.
/// It holds no place anybody can return to, and adoption would clear it the
/// same way; what has to be kept apart from absence is a card that would
/// not answer, not a record that answered and was not one.
fn position_generation_presence<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> PositionPresence
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let total = POSITION_BYTES + DURABLE_OVERHEAD;
    let file = match book.open_file_in_dir(name, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return PositionPresence::Absent,
        Err(_) => return PositionPresence::Unreadable,
    };
    if file.length() as usize != total {
        return PositionPresence::Absent;
    }
    let mut bytes = [0u8; DURABLE_MAX_BYTES];
    if read_exact_file(&file, &mut bytes[..total]).is_err() {
        return PositionPresence::Unreadable;
    }
    let mut payload = [0u8; POSITION_BYTES];
    if decode_durable_record(POSITION_DURABLE_MAGIC, &bytes[..total], &mut payload).is_some() {
        PositionPresence::Present
    } else {
        PositionPresence::Absent
    }
}

/// The pre-durable single position file, answered the same three ways.
fn legacy_position_presence<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> PositionPresence
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = match book.open_file_in_dir(POSITION_FILE, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return PositionPresence::Absent,
        Err(_) => return PositionPresence::Unreadable,
    };
    let mut bytes = [0u8; POSITION_BYTES];
    match file.read(&mut bytes) {
        Ok(len) if decode_position(&bytes[..len]).is_some() => PositionPresence::Present,
        Ok(_) => PositionPresence::Absent,
        Err(_) => PositionPresence::Unreadable,
    }
}

/// The position under a key alone, with no ownership check: only for keys
/// derived by firmware before claims existed, whose directories are read as
/// found. Current keys go through [`read_position_file`].
fn read_position_file_at_legacy_key<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> Option<(u16, u32)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let cache = cache_root.open_dir(CACHE_V2_DIR).ok()?;
    let book = cache.open_dir(key).ok()?;
    read_position_in(&book)
}

/// [`read_position_file`], with a second layer of the same compatibility it
/// already applies inside one directory: when the book's current key holds
/// no position, look under the key firmware before catalog v8 derived for
/// it. Position is the one non-rebuildable thing under a key, and the v8
/// re-key would otherwise strand every inactive book's place in a directory
/// nothing asks for.
///
/// Read-only: the next ordinary position save lands under the current key,
/// and the old directory stays an orphan. `display_name` and `byte_size`
/// come from the book's catalog record; books with no legacy-representable
/// display shape skip the fallback (see
/// `proto::cache::legacy_position_cache_key`). The legacy directory is read
/// without an ownership check, since pre-claim firmware wrote nothing to
/// check.
pub fn read_position_file_or_legacy<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    display_name: &str,
    byte_size: u32,
) -> Option<(u16, u32)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if let Some(found) = read_position_file(root, owner) {
        return Some(found);
    }
    let legacy = proto::cache::legacy_position_cache_key(display_name, byte_size)?;
    read_position_file_at_legacy_key(root, legacy.as_str())
}

#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and every caller only branches on success.
pub fn write_state_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    record: proto::nvm::AppStateRecord,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = open_or_make_dir(root, CACHE_ROOT_DIR)?;
    write_two_generation(
        &cache_root,
        STATE_GENERATIONS,
        STATE_DURABLE_MAGIC,
        &record.encode(),
        Some(proto::nvm::AppStateRecord::V5_ENCODED_LEN),
    )
}

/// Re-key the saved reader state from the place a proven move left to the
/// book's new place. The state names its book only by `(source_hash, size)`,
/// so without this the next boot finds no book and drops its settings.
/// `Ok(false)` for no record, another book's, or a legacy one.
#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and the only caller branches on success.
pub fn carry_app_state_for_move<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    was: (u32, u32),
    now: (u32, u32),
) -> Result<bool, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // Both generations, or nothing: the record is about to be written back as
    // the newest, and with one side refused the one that answered may be the
    // older. Re-keyed, it would replace a newer state, perhaps about another
    // book entirely. A refusal leaves the state as it is, which costs this
    // move's restore at most.
    let Some(mut record) = read_state_file_whole(root)? else {
        return Ok(false);
    };
    if record.legacy_source_identity || (record.source_hash, record.source_size) != was {
        return Ok(false);
    }
    record.source_hash = now.0;
    record.source_size = now.1;
    write_state_file(root, record)?;
    Ok(true)
}

const STATE_GENERATIONS: [&str; 2] = ["STATEA.BIN", "STATEB.BIN"];
/// MarigoldOS v0.4.x durable-state magic; byte-identical for card interchange.
const STATE_DURABLE_MAGIC: [u8; 4] = *b"MGST";

const LIGHT_GENERATIONS: [&str; 2] = ["LIGHTA.BIN", "LIGHTB.BIN"];
const LIGHT_DURABLE_MAGIC: [u8; 4] = *b"MGFL";

/// Read the newest valid LIGHTA/LIGHTB frontlight settings generation.
pub fn read_frontlight_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Option<proto::nvm::FrontlightRecord>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let mut bytes = [0u8; proto::nvm::FrontlightRecord::ENCODED_LEN];
    if read_two_generation(
        &cache_root,
        LIGHT_GENERATIONS,
        LIGHT_DURABLE_MAGIC,
        &mut bytes,
    )
    .found()
    {
        return proto::nvm::FrontlightRecord::decode(&bytes);
    }
    None
}

/// Write dual-channel frontlight settings to the older LIGHTA/LIGHTB generation.
#[allow(clippy::result_unit_err)] // Callers branch on write success only.
pub fn write_frontlight_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    record: proto::nvm::FrontlightRecord,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = open_or_make_dir(root, CACHE_ROOT_DIR)?;
    write_two_generation(
        &cache_root,
        LIGHT_GENERATIONS,
        LIGHT_DURABLE_MAGIC,
        &record.encode(),
        None,
    )
}

/// Read the newest valid STATEA/STATEB generation, falling back to the
/// legacy `/READER/STATE.BIN`. Returns None when every copy is absent,
/// short, or fails its checksum.
pub fn read_state_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Option<proto::nvm::AppStateRecord>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let mut bytes = [0u8; proto::nvm::AppStateRecord::ENCODED_LEN];
    let (read, len) = read_state_generations(&cache_root, &mut bytes);
    if read.found() {
        return proto::nvm::AppStateRecord::decode(&bytes[..len]);
    }
    read_legacy_state_file(&cache_root, &mut bytes)
}

/// The newest STATEA/STATEB record and its length. A card last written
/// before the record carried a font pack holds the shorter record, which is
/// looked for only when no record of the current length could be read.
fn read_state_generations<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    cache_root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    bytes: &mut [u8; proto::nvm::AppStateRecord::ENCODED_LEN],
) -> (TwoGenerationRead, usize)
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let current = read_two_generation(cache_root, STATE_GENERATIONS, STATE_DURABLE_MAGIC, bytes);
    if current.found() {
        return (current, bytes.len());
    }
    let old = proto::nvm::AppStateRecord::V5_ENCODED_LEN;
    let read = read_two_generation(
        cache_root,
        STATE_GENERATIONS,
        STATE_DURABLE_MAGIC,
        &mut bytes[..old],
    );
    // A side refused above may hold a record of the current length, whatever
    // it answers here: the shorter one is used, but not as the whole story.
    let read = match (current, read) {
        (TwoGenerationRead::Fault, TwoGenerationRead::Found { newest, .. }) => {
            TwoGenerationRead::Found {
                saw_both: false,
                newest,
            }
        }
        (TwoGenerationRead::Fault, _) => TwoGenerationRead::Fault,
        (_, read) => read,
    };
    (read, old)
}

/// The record in the legacy `/READER/STATE.BIN`.
fn read_legacy_state_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    cache_root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    bytes: &mut [u8; proto::nvm::AppStateRecord::ENCODED_LEN],
) -> Option<proto::nvm::AppStateRecord>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = cache_root
        .open_file_in_dir(CACHE_STATE_FILE, Mode::ReadOnly)
        .ok()?;
    // One read takes the longest record. Shorter files decode from their
    // actual length.
    let len = file.read(bytes).ok()?;
    proto::nvm::AppStateRecord::decode(&bytes[..len])
}

/// [`read_state_file`] for a caller about to write the record back: `Err`
/// unless both generations answered, since the newer may be the one refused.
#[allow(clippy::result_unit_err)] // Nothing to report beyond fault: callers refuse to overwrite STATEA/B unless both sides answered cleanly.
pub fn read_state_file_whole<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Result<Option<proto::nvm::AppStateRecord>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(cache_root) => cache_root,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(None),
        Err(_) => return Err(()),
    };
    let mut bytes = [0u8; proto::nvm::AppStateRecord::ENCODED_LEN];
    match read_state_generations(&cache_root, &mut bytes) {
        (TwoGenerationRead::Found { saw_both: true, .. }, len) => {
            Ok(proto::nvm::AppStateRecord::decode(&bytes[..len]))
        }
        (
            TwoGenerationRead::Found {
                saw_both: false, ..
            }
            | TwoGenerationRead::Fault,
            _,
        ) => Err(()),
        (TwoGenerationRead::Absent, _) => Ok(read_legacy_state_file(&cache_root, &mut bytes)),
    }
}

/// The next pack files of one walk over the fonts folder: the
/// [`MAX_FONT_PACKS`] lowest names above `after`, in order.
#[derive(Default)]
pub struct FontPackBatch {
    after: Option<FontPackFile>,
    files: heapless::Vec<FontPackFile, MAX_FONT_PACKS>,
}

impl FontPackBatch {
    /// A walk for the names above `after`, or from the start.
    pub fn after(after: Option<FontPackFile>) -> Self {
        Self {
            after,
            files: heapless::Vec::new(),
        }
    }

    /// Offer a file of the folder by its 8.3 name.
    pub fn offer(&mut self, name: &str) {
        let Some((base, extension)) = name.rsplit_once('.') else {
            return;
        };
        if base.is_empty() || extension != proto::font_pack::FONT_PACK_EXTENSION {
            return;
        }
        let Some(file) = FontPackFile::new(name) else {
            return;
        };
        if self
            .after
            .is_some_and(|after| file.as_str() <= after.as_str())
        {
            return;
        }
        let at = self
            .files
            .iter()
            .position(|held| held.as_str() >= file.as_str())
            .unwrap_or(self.files.len());
        if self.files.get(at) == Some(&file) {
            return;
        }
        if self.files.is_full() {
            if at == self.files.len() {
                return;
            }
            self.files.pop();
        }
        let _ = self.files.insert(at, file);
    }

    pub fn files(&self) -> &[FontPackFile] {
        &self.files
    }

    /// Whether the folder may hold more names above this batch's last.
    pub fn is_full(&self) -> bool {
        self.files.is_full()
    }
}

/// What [`scan_font_packs`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontPackScan {
    pub count: usize,
    /// The card would not read the header of a file, which was passed over.
    pub unread: bool,
}

/// List the font packs on the card into `packs`, in file name order. Only
/// each file's header is read. A file that is not a whole pack is passed
/// over, and so is a second copy of a pack. `Err` when the card would not
/// say what the folder holds, which is not the same as holding no packs.
/// Each walk of the folder takes the next names in order, so files that are
/// not packs, such as the sidecars a Mac leaves, cost walks but hide nothing.
#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and every caller only branches on success.
pub fn scan_font_packs<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    packs: &mut [FontPackEntry; MAX_FONT_PACKS],
) -> Result<FontPackScan, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    use embedded_sdmmc::Error::{NotFound, OpenedFileAsDir};
    let mut scan = FontPackScan {
        count: 0,
        unread: false,
    };
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(NotFound | OpenedFileAsDir) => return Ok(scan),
        Err(_) => return Err(()),
    };
    let fonts = match cache_root.open_dir(FONT_PACK_DIR) {
        Ok(dir) => dir,
        Err(NotFound | OpenedFileAsDir) => return Ok(scan),
        Err(_) => return Err(()),
    };
    let mut after = None;
    loop {
        let mut batch = FontPackBatch::after(after);
        let walked = fonts.iterate_dir(|entry| {
            if !entry.attributes.is_directory() {
                let mut name = String::<SHORT_NAME_BYTES>::new();
                if write!(name, "{}", entry.name).is_ok() {
                    batch.offer(name.as_str());
                }
            }
            ControlFlow::Continue(())
        });
        if walked.is_err() {
            return Err(());
        }
        for file in batch.files() {
            let header = match read_font_pack_header(&fonts, file.as_str()) {
                Ok(Some(header)) => header,
                Ok(None) => continue,
                Err(()) => {
                    scan.unread = true;
                    continue;
                }
            };
            if header.identity == 0
                || packs[..scan.count]
                    .iter()
                    .any(|known| known.identity == header.identity)
            {
                continue;
            }
            packs[scan.count] = FontPackEntry {
                identity: header.identity,
                file: *file,
            };
            scan.count += 1;
            if scan.count == packs.len() {
                return Ok(scan);
            }
        }
        if !batch.is_full() {
            break;
        }
        after = batch.files().last().copied();
    }
    Ok(scan)
}

/// The header of a pack file, when the file is as long as it says. `Err`
/// when the card would not read it.
fn read_font_pack_header<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    fonts: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> Result<Option<FontPackHeader>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = fonts
        .open_file_in_dir(name, Mode::ReadOnly)
        .map_err(|_| ())?;
    read_open_font_pack_header(&file)
}

fn read_open_font_pack_header<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Result<Option<FontPackHeader>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut header_bytes = [0u8; FONT_PACK_HEADER_BYTES];
    if file.read(&mut header_bytes).map_err(|_| ())? != FONT_PACK_HEADER_BYTES {
        return Ok(None);
    }
    Ok(FontPackHeader::decode(&header_bytes)
        .ok()
        .filter(|header| file.length() == header.total_len))
}

/// Make the faces of the layout's pack resident, when the layout is set in
/// a pack whose faces the store does not hold. False when they are wanted
/// and cannot be read.
pub fn load_layout_font_pack<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &mut ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(pack) = library.custom_font_faces_wanted() else {
        return true;
    };
    let Some(entry) = library.font_pack_entry(pack) else {
        return false;
    };
    let mut faces = [FontPackFaceRecord::EMPTY; crate::store::MAX_CUSTOM_FONT_FACES];
    match read_font_pack_faces(root, entry.file.as_str(), entry.identity, &mut faces) {
        Some(count) => {
            library.set_font_pack_faces(entry.identity, &faces[..count]);
            true
        }
        None => false,
    }
}

/// Make the display name of the pack at `pack` the resident name. A pack
/// whose name cannot be read is given an empty one.
pub fn load_font_pack_name<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &mut ReaderStore,
    pack: u8,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if library.font_pack_name_is_for(pack) {
        return;
    }
    let Some(entry) = library.font_pack_entry(pack) else {
        return;
    };
    let name = read_font_pack_name(root, entry.file.as_str(), entry.identity);
    library.set_font_pack_name(pack, name.as_ref().map_or("", |name| name.as_str()));
}

/// One face record of the open pack `file`, which must still be the pack
/// `identity`. The faces resident for the layout are left alone.
pub fn read_font_pack_face<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    identity: u64,
    size_px: u8,
    style: u8,
) -> Option<FontPackFaceRecord>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let header = read_open_font_pack_header(file).ok()??;
    if header.identity != identity {
        return None;
    }
    file.seek_from_start(header.face_table_offset).ok()?;
    let mut bytes = [0u8; FONT_PACK_FACE_RECORD_BYTES];
    for _ in 0..usize::from(header.face_count).min(crate::store::MAX_CUSTOM_FONT_FACES) {
        if file.read(&mut bytes).ok()? != FONT_PACK_FACE_RECORD_BYTES {
            return None;
        }
        let face = FontPackFaceRecord::decode(&bytes).ok()?;
        if face.size_px == size_px && face.style == style {
            return Some(face);
        }
    }
    None
}

/// The face records of the pack in `name`, into `faces`, and how many. The
/// file must still be the pack `identity`: a card can be changed under a
/// list that was read earlier.
fn read_font_pack_faces<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
    identity: u64,
    faces: &mut [FontPackFaceRecord; crate::store::MAX_CUSTOM_FONT_FACES],
) -> Option<usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let fonts = cache_root.open_dir(FONT_PACK_DIR).ok()?;
    let file = fonts.open_file_in_dir(name, Mode::ReadOnly).ok()?;
    let header = read_open_font_pack_header(&file).ok()??;
    if header.identity != identity {
        return None;
    }
    let face_count = usize::from(header.face_count).min(faces.len());
    file.seek_from_start(header.face_table_offset).ok()?;
    let mut face_bytes = [0u8; FONT_PACK_FACE_RECORD_BYTES];
    for face in faces.iter_mut().take(face_count) {
        if file.read(&mut face_bytes).ok()? != FONT_PACK_FACE_RECORD_BYTES {
            return None;
        }
        *face = FontPackFaceRecord::decode(&face_bytes).ok()?;
    }
    Some(face_count)
}

/// The display name stored in the pack in `name`, when the file is still
/// the pack `identity`.
fn read_font_pack_name<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
    identity: u64,
) -> Option<heapless::String<{ crate::store::MAX_CUSTOM_FONT_NAME }>>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let fonts = cache_root.open_dir(FONT_PACK_DIR).ok()?;
    let file = fonts.open_file_in_dir(name, Mode::ReadOnly).ok()?;
    let header = read_open_font_pack_header(&file).ok()??;
    if header.identity != identity {
        return None;
    }
    file.seek_from_start(header.name_offset).ok()?;
    let mut name_bytes = [0u8; proto::font_pack::FONT_PACK_MAX_NAME_BYTES];
    let name_len = header.name_len as usize;
    if file.read(name_bytes.get_mut(..name_len)?).ok()? != name_len {
        return None;
    }
    decode_font_pack_name(header, &name_bytes[..name_len]).ok()
}

const WIFI_FILE: &str = "WIFI.BIN";
const WIFI_GENERATIONS: [&str; 2] = ["WIFIA.BIN", "WIFIB.BIN"];
/// The AP hint's own generation pair, separate from the credentials' —
/// see [`proto::nvm::WifiApHintRecord`] for why the two are not one record.
const WIFI_HINT_GENERATIONS: [&str; 2] = ["WIFHA.BIN", "WIFHB.BIN"];
/// MarigoldOS v0.4.x durable-credentials magic; byte-identical for card
/// interchange.
const WIFI_DURABLE_MAGIC: [u8; 4] = *b"MGWF";
const WIFI_HINT_DURABLE_MAGIC: [u8; 4] = *b"CAWH";

/// Write the onboarding portal's credentials to alternating WIFIA/WIFIB.
#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and every caller only branches on success.
pub fn write_wifi_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    record: proto::nvm::WifiCredentialsRecord,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = open_or_make_dir(root, CACHE_ROOT_DIR)?;
    write_two_generation(
        &cache_root,
        WIFI_GENERATIONS,
        WIFI_DURABLE_MAGIC,
        &record.encode(),
        None,
    )
}

/// Delete every stored credential copy (legacy WIFI.BIN and both
/// generations); missing files count as success.
pub fn delete_wifi_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(cache_root) = root.open_dir(CACHE_ROOT_DIR) else {
        return true;
    };
    let mut ok = true;
    for name in [
        WIFI_FILE,
        WIFI_GENERATIONS[0],
        WIFI_GENERATIONS[1],
        // Forgetting a network forgets which AP served it. Leaving the hint
        // would steer the next join for a *different* network toward it —
        // the SSID hash refuses that, but a hint for a network the user
        // deliberately dropped has no reason to survive either.
        WIFI_HINT_GENERATIONS[0],
        WIFI_HINT_GENERATIONS[1],
    ] {
        ok &= upload_store::remove_file_reclaiming_clusters(&cache_root, name)
            != upload_store::RemoveStatus::Failed;
    }
    ok
}

/// Persist which AP the station last associated through, so the next session
/// can join it directly instead of sweeping every channel.
///
/// Failure is ignored by callers by design: the hint is an accelerator, and a
/// session that cannot write one simply scans next time.
#[allow(clippy::result_unit_err)] // Same as the credentials writer above: the card gives no distinguishable reason, and the only caller branches on success.
pub fn write_wifi_hint_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    record: proto::nvm::WifiApHintRecord,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = open_or_make_dir(root, CACHE_ROOT_DIR)?;
    write_two_generation(
        &cache_root,
        WIFI_HINT_GENERATIONS,
        WIFI_HINT_DURABLE_MAGIC,
        &record.encode(),
        None,
    )
}

/// Read the stored AP hint. `None` for missing, torn, or nonsensical —
/// every one of which just means the next join scans.
pub fn read_wifi_hint_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Option<proto::nvm::WifiApHintRecord>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let mut bytes = [0u8; proto::nvm::WifiApHintRecord::ENCODED_LEN];
    read_two_generation(
        &cache_root,
        WIFI_HINT_GENERATIONS,
        WIFI_HINT_DURABLE_MAGIC,
        &mut bytes,
    )
    .found()
    .then(|| proto::nvm::WifiApHintRecord::decode(&bytes))
    .flatten()
}

/// Read the newest WIFIA/WIFIB generation, falling back to legacy WIFI.BIN;
/// None when every copy is missing, short, or corrupt.
pub fn read_wifi_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Option<proto::nvm::WifiCredentialsRecord>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let mut bytes = [0u8; proto::nvm::WifiCredentialsRecord::ENCODED_LEN];
    if read_two_generation(
        &cache_root,
        WIFI_GENERATIONS,
        WIFI_DURABLE_MAGIC,
        &mut bytes,
    )
    .found()
    {
        return proto::nvm::WifiCredentialsRecord::decode(&bytes);
    }
    let file = cache_root
        .open_file_in_dir(WIFI_FILE, Mode::ReadOnly)
        .ok()?;
    let len = file.read(&mut bytes).ok()?;
    proto::nvm::WifiCredentialsRecord::decode(&bytes[..len])
}

/// Read just the book's total page count from the V2 index header,
/// without loading any section records. Used at boot restore so the Home
/// progress bar has a denominator before the book is opened. Returns 0 if the
/// index is missing, stale, for another book, or unfinished: a build still
/// publishing or walked away from has counted only the pages it reached.
pub fn read_v2_book_total_pages<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    custom_font_identity: u64,
) -> u32
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match read_v2_book_pagination(root, owner, source_identity) {
        Some(index)
            if index.complete && index.layout.custom_font_identity == custom_font_identity =>
        {
            index.total_pages
        }
        _ => 0,
    }
}

/// What a book index on the card says about its pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BookPagination {
    /// The book's length when `complete`. While a build is still publishing,
    /// only a floor under it, which nothing may divide by.
    pub total_pages: u32,
    pub layout: proto::nvm::PageLayout,
    pub complete: bool,
}

/// The book index's page total and the pagination it counts in, when the
/// index on the card is this source's.
pub fn read_v2_book_pagination<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
) -> Option<BookPagination>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_book_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; BOOK_V2_HEADER_BYTES];
        read_exact_file(file, &mut header_bytes).ok()?;
        let header = decode_book_v2_header(&header_bytes).ok()?;
        if header.source_hash != source_identity.0 || header.source_size != source_identity.1 {
            return None;
        }
        Some(BookPagination {
            total_pages: header.total_pages,
            layout: proto::nvm::PageLayout {
                font_config: header.font_config,
                custom_font_identity: header.custom_font_identity,
            },
            complete: !header.partial && header.resume_spine == 0,
        })
    })
    .flatten()
}

/// Whether the book's v2 index header on disk marks an unfinished progressive
/// build (`resume_spine != 0`) for `source_identity` and the store's active
/// layout. Returns `None` if `BOOK.BIN` is missing, unreadable, invalid, or
/// does not match this source and layout.
pub fn v2_book_index_unfinished<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    library: &ReaderStore,
) -> Option<bool>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_book_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; BOOK_V2_HEADER_BYTES];
        read_exact_file(file, &mut header_bytes).ok()?;
        let header = decode_book_v2_header(&header_bytes).ok()?;
        if header.source_hash != source_identity.0
            || header.source_size != source_identity.1
            || header.font_config
                != layout::reader_layout_config(library.type_settings(), library.portrait())
            || header.custom_font_identity != library.custom_font_identity()
        {
            return None;
        }
        Some(header.resume_spine != 0)
    })
    .flatten()
}

/// Bounds the TOC and label counts a BOOK.BIN header may claim before any
/// body loader trusts them.
fn v2_toc_label_bounds_ok(header: &BookV2Header) -> bool {
    header.toc_count as usize <= MAX_SD_TOC_ITEMS
        && header.toc_text_bytes as usize <= MAX_SD_TOC_TEXT_BYTES
        && header.title_text_bytes as usize <= 64
        && header.author_text_bytes as usize <= 64
}

/// Read the TOC records and text at the file's current position (just past
/// the section records) into the library. The one decoder of BOOK.BIN's
/// TOC body — `load_v2_book_index` and `load_v2_book_labels_and_toc` both
/// call it. On any failure the library's TOC is left cleared and false is
/// returned.
fn read_v2_toc_into_library<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    header: &BookV2Header,
    library: &mut ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !read_records_batched(
        file,
        TOC_RECORD_BYTES,
        header.toc_count as usize,
        |index, bytes| {
            let Ok(record) = decode_toc(bytes) else {
                return false;
            };
            if !toc_record_fits_text(record, header.toc_text_bytes) {
                return false;
            }
            library.toc[index] = record;
            library.toc_page[index] = 0;
            library.toc_page_known[index] = false;
            true
        },
    ) {
        library.clear_toc();
        return false;
    }
    let text_len = header.toc_text_bytes as usize;
    if text_len > 0 && read_exact_file(file, &mut library.toc_text[..text_len]).is_err() {
        library.clear_toc();
        return false;
    }
    library.toc_text_len = text_len;
    // Outside the text: the records above carry the spine target, which is
    // what the TOC navigates by, and a book whose headings are all empty has
    // records and no text at all. Adopting the records and leaving the count
    // at zero threw those targets away, and on a reindex wrote the loss back
    // to the card. Every record here already passed its bounds check against
    // `toc_text_bytes`, so a title in a book with no text reads as empty
    // rather than out of range.
    library.toc_count = header.toc_count as usize;
    true
}

/// Read the title/author labels at the file's current position (just past
/// the TOC text) and publish them to the library — the shared tail of both
/// BOOK.BIN body loaders. A book with neither label leaves the store's
/// labels untouched.
fn read_v2_labels_into_library<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    header: &BookV2Header,
    library: &mut ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut title = [0u8; 64];
    let mut author = [0u8; 64];
    let mut title_str = "";
    let mut author_str = "";
    if header.title_text_bytes > 0 {
        let title_len = header.title_text_bytes as usize;
        if read_exact_file(file, &mut title[..title_len]).is_err() {
            return false;
        }
        let Ok(parsed_title) = core::str::from_utf8(&title[..title_len]) else {
            return false;
        };
        title_str = parsed_title;
    }
    if header.author_text_bytes > 0 {
        let author_len = header.author_text_bytes as usize;
        if read_exact_file(file, &mut author[..author_len]).is_err() {
            return false;
        }
        let Ok(parsed_author) = core::str::from_utf8(&author[..author_len]) else {
            return false;
        };
        author_str = parsed_author;
    }
    if header.title_text_bytes > 0 || header.author_text_bytes > 0 {
        library.set_book_labels(title_str, author_str);
    }
    true
}

pub fn load_v2_book_index<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    library: &mut ReaderStore,
) -> BookIndexLoadResult
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_book_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; BOOK_V2_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return BookIndexLoadResult::Invalid;
        }
        let Ok(header) = decode_book_v2_header(&header_bytes) else {
            return BookIndexLoadResult::Invalid;
        };
        if header.source_hash != source_identity.0
            || header.source_size != source_identity.1
            || header.font_config
                != layout::reader_layout_config(library.type_settings(), library.portrait())
            || header.custom_font_identity != library.custom_font_identity()
            || header.section_count as usize > MAX_BOOK_SECTIONS
            || !v2_toc_label_bounds_ok(&header)
            || header.total_pages == 0
        {
            return BookIndexLoadResult::Invalid;
        }
        let sections = &mut library.book_sections;
        sections.clear();
        let mut prev_anchor: Option<ContentAnchor> = None;
        let mut expected_start_page = 0u32;
        if !read_records_batched(
            file,
            BOOK_V2_SECTION_RECORD_BYTES,
            header.section_count as usize,
            |index, bytes| {
                let Ok(record) = decode_book_v2_section(bytes) else {
                    return false;
                };
                if record.section as usize != index
                    || record.page_count == 0
                    || record.start_page != expected_start_page
                {
                    return false;
                }
                let anchor = ContentAnchor::at(record.spine, record.logical_offset);
                if let Some(prev) = prev_anchor {
                    if anchor < prev {
                        return false;
                    }
                }
                prev_anchor = Some(anchor);
                let Some(next_start) =
                    expected_start_page.checked_add(u32::from(record.page_count))
                else {
                    return false;
                };
                expected_start_page = next_start;
                sections.push(record)
            },
        ) {
            library.clear_book_index();
            return BookIndexLoadResult::Invalid;
        }
        if expected_start_page != header.total_pages {
            library.clear_book_index();
            return BookIndexLoadResult::Invalid;
        }
        if !read_v2_toc_into_library(file, &header, library) {
            library.clear_book_index();
            return BookIndexLoadResult::Invalid;
        }
        if !read_v2_labels_into_library(file, &header, library) {
            library.clear_book_index();
            return BookIndexLoadResult::Invalid;
        }
        library.commit_book_index(header.total_pages, header.partial);
        library.set_book_has_images(header.has_images);
        BookIndexLoadResult::Hit {
            unfinished: header.resume_spine != 0,
        }
    })
    .unwrap_or(BookIndexLoadResult::Miss)
}

/// Read just the stored EPUB title from a book's v2 cache index, skipping the
/// section records and the rest of the body. The Library list uses this to
/// label books whose on-disk name can't carry a real title (8.3 upload names)
/// with the title learned the last time the book was opened. Returns false
/// (leaving `out` untouched) when there is no cache for the book, the cached
/// identity doesn't match, the header's counts are past the index loaders'
/// bounds, or the cache holds no title.
pub fn read_cached_book_title<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    out: &mut String<64>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_book_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; BOOK_V2_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return false;
        }
        let Ok(header) = decode_book_v2_header(&header_bytes) else {
            return false;
        };
        // The same bounds the index loaders hold the header to: the offset
        // below is summed from these counts, and a header past them is not
        // one this build wrote, whatever the sum would come to.
        if header.source_hash != source_identity.0
            || header.source_size != source_identity.1
            || header.title_text_bytes == 0
            || header.section_count as usize > MAX_BOOK_SECTIONS
            || !v2_toc_label_bounds_ok(&header)
        {
            return false;
        }
        // The same body order write_v2_book_index lays down and
        // load_v2_book_index reads through.
        let title_offset = book_v2_title_offset(header) as u32;
        if file.seek_from_start(title_offset).is_err() {
            return false;
        }
        let title_len = header.title_text_bytes as usize;
        let mut title = [0u8; 64];
        if read_exact_file(file, &mut title[..title_len]).is_err() {
            return false;
        }
        let Ok(title_str) = core::str::from_utf8(&title[..title_len]) else {
            return false;
        };
        out.clear();
        let _ = out.push_str(title_str);
        true
    })
    .unwrap_or(false)
}

/// What a cache's BOOK.BIN had to say about itself.
///
/// The three cases are not interchangeable, because a cache key is only 28
/// bits of hash and collisions are an accepted possibility. `Absent` says the
/// cache has no index — nothing usable is there, whoever it belongs to.
/// `Unreadable` says there *is* an index and we could not tell whose it is,
/// which is exactly when a caller about to delete has to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheHeader {
    Present(BookV2Header),
    /// No BOOK.BIN at all.
    Absent,
    /// BOOK.BIN is there and says nothing usable: truncated, corrupt, or the
    /// read failed.
    Unreadable,
}

/// Read a book cache's v2 header, for its stored source identity and section
/// count. Used by the orphan sweep to decide whether a cache still belongs to
/// a book on the card, and by the clear to prove a key names the book it was
/// asked about.
pub fn read_cache_header<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> CacheHeader
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // Opened step by step rather than through `with_v2_book_file`, which
    // folds every failure into one `None`. A directory that is not there and
    // a directory that would not open are the same value to it, and the
    // difference is the whole point here.
    macro_rules! open {
        ($opened:expr) => {
            match $opened {
                Ok(handle) => handle,
                Err(embedded_sdmmc::Error::NotFound) => return CacheHeader::Absent,
                Err(_) => return CacheHeader::Unreadable,
            }
        };
    }
    let cache_root = open!(root.open_dir(CACHE_ROOT_DIR));
    let cache = open!(cache_root.open_dir(CACHE_V2_DIR));
    let book_dir = open!(cache.open_dir(key));
    let file = open!(book_dir.open_file_in_dir(CACHE_BOOK_FILE, Mode::ReadOnly));
    let mut header_bytes = [0u8; BOOK_V2_HEADER_BYTES];
    if read_exact_file(&file, &mut header_bytes).is_err() {
        return CacheHeader::Unreadable;
    }
    match decode_book_v2_header(&header_bytes) {
        Ok(header) => CacheHeader::Present(header),
        Err(_) => CacheHeader::Unreadable,
    }
}

/// Section files deleted per directory-listing pass. embedded-sdmmc will not
/// let a file be opened while an iteration holds the volume lock, so names are
/// collected first and deleted once the walk has returned, and the loop
/// re-lists until the directory comes back empty.
///
/// The batch is what keeps that staging off the stack budget: 16 short names
/// is 392 B, against the 7,680 B a whole `MAX_BOOK_SECTIONS` book would need,
/// and it costs 20 extra listings only for a book at that cap — an ordinary
/// book empties in two or three passes. The deepest caller is the publish
/// failure path inside the EPUB-open chain, which is why this is sized rather
/// than left to the book.
const SECTION_SWEEP_BATCH: usize = 16;

/// A FAT short name at its widest: `NNNNNNNN.EXT`.
const SHORT_NAME_BYTES: usize = 12;

/// Delete one book cache completely: every section file, BOOK/TOC/COVER/CONT,
/// then the emptied `SECTIONS/` and `<key>/` directories themselves. Returns
/// whether the cache is actually gone.
///
/// Nothing here trusts the cache's own header for what to delete. It used to
/// remove sections by generated name over `0..section_count`, which left a
/// header that undercounted (a torn write, a truncated build) with orphan
/// section files that no later pass could name — the sweep reads
/// `section_count` from the same BOOK.BIN this deletes, so once the header was
/// gone the leftovers were unnameable and `SECTIONS/` stayed non-empty
/// forever. `SECTIONS/` is enumerated instead, so what is on the card decides
/// what gets deleted.
///
/// BOOK.BIN goes first, deliberately. It is the cache's liveness marker, so an
/// interrupted delete leaves a cache that reads as absent and gets rebuilt,
/// rather than a header advertising sections that are no longer there.
///
/// The global reading position in READER/STATE.BIN is never touched.
/// Delete every rebuildable artifact in an open book directory. Positions
/// are untouched, and so is the claim: ownership evidence must live exactly
/// as long as the positions it vouches for, so its lifecycle belongs to the
/// callers, not to this sweep of derivables. True when everything named
/// went.
///
/// Names that a cut carry (see [`carry_pagination`]) left sharing a chain
/// with the directory its markers name are unlinked, not freed. A marker the
/// card will not read refuses the clear.
fn empty_book_dir_artifacts<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    for ext in [FORWARD_MARKER_EXT, BACK_MARKER_EXT] {
        match read_marker(book, ext) {
            MarkerRead::Present(other) => {
                if !unlink_twins_against(root, book, other.as_str()) {
                    return false;
                }
            }
            MarkerRead::Absent => {}
            MarkerRead::Fault => return false,
        }
    }
    let mut cleared = true;
    // The image index before its packs, so a cut part way leaves no index
    // naming decodes in a deleted pack.
    for name in [
        CACHE_BOOK_FILE,
        CACHE_TOC_FILE,
        CACHE_COVER_FILE,
        CACHE_CONTENT_FILE,
        proto::image::index::IMAGE_REFIT_FILE,
        proto::image::index::IMAGE_INDEX_FILE,
        proto::image::pack::LANDSCAPE_PACK_FILE,
        proto::image::pack::PORTRAIT_PACK_FILE,
        proto::image::pack::SPOOL_FILE,
    ] {
        if upload_store::remove_file_reclaiming_clusters(book, name)
            == upload_store::RemoveStatus::Failed
        {
            cleared = false;
        }
    }
    match book.open_dir(CACHE_SECTIONS_DIR) {
        Ok(sections) => {
            if !empty_sections_dir(&sections) {
                cleared = false;
            }
        }
        Err(embedded_sdmmc::Error::NotFound) => {}
        // A file under the directory's name is nothing of ours either, and
        // refusing over it would refuse every claim of this directory.
        Err(embedded_sdmmc::Error::OpenedFileAsDir) => {
            if upload_store::remove_file_reclaiming_clusters(book, CACHE_SECTIONS_DIR)
                == upload_store::RemoveStatus::Failed
            {
                cleared = false;
            }
        }
        Err(_) => cleared = false,
    }
    if cleared {
        // The SECTIONS handle has dropped; the empty directory can go now,
        // with its chain. A refusal here leaves an empty directory, not
        // cache data, so it does not make the clear a failure.
        let _ = upload_store::remove_dir_reclaiming_clusters(book, CACHE_SECTIONS_DIR);
    }
    // The markers have been used; they are derivable like the rest.
    for ext in [FORWARD_MARKER_EXT, BACK_MARKER_EXT] {
        if remove_any_marker(book, ext).is_err() {
            cleared = false;
        }
    }
    cleared
}

/// How many layouts of one book keep their pagination.
///
/// Two, because the flow that hurts is the flip and the flip back. A third
/// costs another paginated copy of the whole book on the card for a
/// configuration the reader has left.
pub const MAX_RESIDENT_LAYOUTS: usize = 2;

/// Room for every layout key there is. `ui::reading::layout_key` uses all
/// eight bits (`size`, `weight`, `family`, `portrait`, `alignment`,
/// `suppress_images`), so 256 holds the whole space and a listing cannot
/// come back short. A smaller buffer would drop names once a card went over
/// the bound, which is the one situation the listing exists to notice.
const LAYOUT_KEY_COUNT: usize = 256;

/// The layouts this book has section files for, read off the card.
///
/// Listed rather than recorded. A record claiming an eviction that did not
/// happen loses the bound for good: the files still load, nothing counts them,
/// and no later pass looks. The directory cannot lie about itself.
///
/// `None` is the card declining to answer, which is not the empty list. A
/// refused read that reads as "nothing here" is the same lost bound by a
/// different route: the caller decides no eviction is needed and writes one
/// more layout on top of however many are really there.
pub fn resident_layouts<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Option<heapless::Vec<u8, LAYOUT_KEY_COUNT>>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    let empty: heapless::Vec<u8, LAYOUT_KEY_COUNT> = heapless::Vec::new();
    // One handle down the chain, as the build does, so this costs one
    // directory slot rather than four.
    let mut dir = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return Some(empty),
        Err(_) => return None,
    };
    for step in [CACHE_V2_DIR, owner.key] {
        match dir.change_dir(step) {
            Ok(()) => {}
            Err(embedded_sdmmc::Error::NotFound) => return Some(empty),
            Err(_) => return None,
        }
    }
    match book_dir_claim(&dir, owner) {
        ClaimState::MineActive => {}
        // The claim is unreadable, so whether anything here is ours is
        // exactly what cannot be established.
        ClaimState::Fault => return None,
        // Someone else's directory, or one nothing vouches for. This book
        // keeps nothing in it and evicts nothing from it.
        _ => return Some(empty),
    }
    match dir.change_dir(CACHE_SECTIONS_DIR) {
        Ok(()) => {}
        Err(embedded_sdmmc::Error::NotFound) => return Some(empty),
        Err(_) => return None,
    }
    let mut found: heapless::Vec<u8, LAYOUT_KEY_COUNT> = heapless::Vec::new();
    let listed = dir.iterate_dir(|entry| {
        if entry.attributes.is_directory() || found.is_full() {
            return ControlFlow::Continue(());
        }
        let mut name = String::<SHORT_NAME_BYTES>::new();
        if write!(name, "{}", entry.name).is_err() {
            return ControlFlow::Continue(());
        }
        if let Some(layout) = proto::cache::layout_of_section_file(name.as_str()) {
            if !found.contains(&layout) {
                let _ = found.push(layout);
            }
        }
        ControlFlow::Continue(())
    });
    // A listing that stopped partway has seen some of the names, and the ones
    // it did not see are the ones that matter.
    listed.ok().map(|()| found)
}

/// Delete one layout's section files and nothing else.
///
/// The book index stays. It is one file for the book rather than one per
/// layout, and the surviving layout needs its labels and TOC to rebuild an
/// index from the sections it still has.
pub fn evict_layout_sections<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
    layout: u8,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // Every step down to the sections answers the same way. A directory that
    // is not there is nothing to delete, so this layout is gone and the bound
    // holds. Any other error is the card refusing, and the files are still
    // there and still counted, so the caller has to hear no and try again on
    // the next open. Reporting success would drop the layout from the
    // caller's list and lose the bound for good.
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    let cache = match cache_root.open_dir(CACHE_V2_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    let book = match cache.open_dir(key) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    match book.open_dir(CACHE_SECTIONS_DIR) {
        Ok(sections) => delete_layout_sections(&sections, layout),
        Err(embedded_sdmmc::Error::NotFound) => true,
        Err(_) => false,
    }
}

/// Make room for `keep` among this book's stored layouts.
///
/// Runs only before a layout's first index is written, the one moment a book
/// gains one. Evicting on every open would mean evicting whatever the reader
/// is not using at this instant, which keeps no pagination at all.
///
/// `false` means a delete was refused and the layout it named is still
/// counted, so the next open tries again. The caller builds either way:
/// eviction only runs when a build was going to happen, so refusing over a
/// failed delete would refuse a book because the card would not free a file.
pub fn evict_layouts_for<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    keep: u8,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(mut resident) = resident_layouts(root, owner) else {
        // Deciding what to evict from a list that might be short is the same
        // lost bound as evicting nothing, so the answer is no.
        return false;
    };
    // What the bound governs is how many layouts the book holds when this
    // open is done. One already on the card is one of them; one that is
    // arriving needs a slot left free for it.
    let budget = if resident.contains(&keep) {
        MAX_RESIDENT_LAYOUTS
    } else {
        MAX_RESIDENT_LAYOUTS - 1
    };
    if resident.len() <= budget {
        return true;
    }
    // Eviction frees section files before the build claims the directory,
    // so settle any unsettled carry first. A card that will not settle
    // evicts nothing.
    if open_v2_book_dir_for_writer(root, owner).is_none() {
        return false;
    }
    // Nothing on the card says which layout the reader used last, and a record
    // that did could drift from the files. The lowest key that is not the one
    // arriving is the deterministic choice.
    resident.sort_unstable();
    while resident.len() > budget {
        let Some(victim) = resident.iter().copied().find(|layout| *layout != keep) else {
            break;
        };
        if !evict_layout_sections(root, owner.key, victim) {
            return false;
        }
        resident.retain(|layout| *layout != victim);
    }
    resident.len() <= budget
}

/// The spine item a finished content capture ended on.
///
/// Once another layout has rewritten the shared book index, this is the only
/// thing left on the card that knows how far the book goes. A capture's
/// header stays incomplete until its walk reaches the end, and the last
/// record that walk writes is its final spine-end marker.
///
/// `None` for no capture, one written for another file under the same key, or
/// one whose walk did not finish.
pub fn captured_final_spine<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
) -> Option<u16>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_content_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; CONTENT_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return None;
        }
        let header = proto::cache::decode_content_header(&header_bytes).ok()?;
        if !header.complete
            || header.source_hash != source_identity.0
            || header.source_size != source_identity.1
        {
            return None;
        }
        // The final record is a bare spine-end marker, so it sits exactly one
        // record header back from the end.
        let at = (header.content_len as usize).checked_sub(CONTENT_RECORD_HEADER_BYTES)?;
        if at < CONTENT_HEADER_BYTES || file.seek_from_start(at as u32).is_err() {
            return None;
        }
        let mut record_bytes = [0u8; CONTENT_RECORD_HEADER_BYTES];
        if read_exact_file(file, &mut record_bytes).is_err() {
            return None;
        }
        let record = proto::cache::decode_content_record_header(&record_bytes).ok()?;
        record.spine_end.then_some(record.spine_index)
    })
    .flatten()
}

/// How many section files one layout has on the card.
///
/// `None` when the card would not say. Counted rather than inferred from the
/// ordinals a scan reached: a scan stops at the first ordinal it cannot open,
/// and a set with a hole in it stops early while more files sit past the gap.
fn count_layout_section_files<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sections: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    layout: u8,
) -> Option<usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    let mut found = 0usize;
    let listed = sections.iterate_dir(|entry| {
        if entry.attributes.is_directory() {
            return ControlFlow::Continue(());
        }
        let mut name = String::<SHORT_NAME_BYTES>::new();
        if write!(name, "{}", entry.name).is_ok()
            && proto::cache::layout_of_section_file(name.as_str()) == Some(layout)
        {
            found += 1;
        }
        ControlFlow::Continue(())
    });
    listed.ok().map(|()| found)
}

fn layout_section_file_count<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    layout: u8,
) -> Option<usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_sections_dir(root, owner, |sections| {
        let sections = sections?;
        count_layout_section_files(sections, layout)
    })
}

/// Read-only payload check for `BOOK.BIN`'s TOC records and UTF-8 title/author
/// labels, matching [`read_v2_toc_into_library`] and [`read_v2_labels_into_library`]
/// without mutating [`ReaderStore`].
fn validate_v2_toc_and_labels<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    header: &BookV2Header,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !read_records_batched(
        file,
        TOC_RECORD_BYTES,
        header.toc_count as usize,
        |_index, bytes| {
            let Ok(record) = decode_toc(bytes) else {
                return false;
            };
            toc_record_fits_text(record, header.toc_text_bytes)
        },
    ) {
        return false;
    }
    let mut buf = [0u8; 64];
    let mut remaining = header.toc_text_bytes as usize;
    while remaining > 0 {
        let chunk = remaining.min(buf.len());
        if read_exact_file(file, &mut buf[..chunk]).is_err() {
            return false;
        }
        remaining -= chunk;
    }
    for len in [header.title_text_bytes, header.author_text_bytes] {
        let len = len as usize;
        if len > 0 {
            if read_exact_file(file, &mut buf[..len]).is_err() {
                return false;
            }
            if core::str::from_utf8(&buf[..len]).is_err() {
                return false;
            }
        }
    }
    true
}

/// Read the validated section header and its first logical page anchor.
fn read_reindex_section<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source_identity: (u32, u32),
    want_config: u32,
    want_font: u64,
) -> Option<(SectionV2Header, u32)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut bytes = [0u8; SECTION_V2_HEADER_BYTES];
    if read_exact_file(file, &mut bytes).is_err() {
        return None;
    }
    let header = decode_section_v2_header(&bytes).ok()?;
    if header.source_hash != source_identity.0
        || header.source_size != source_identity.1
        || header.font_config != want_config
        || header.custom_font_identity != want_font
        || header.page_count == 0
        || header.degraded
    {
        return None;
    }
    // The header goes down before the body it describes, `ends_spine`
    // with it, so a write that tore partway through leaves a section
    // claiming to finish a chapter it no longer holds. The header says
    // exactly how long the file should be.
    if file.length() as usize != proto::cache::section_v2_cache_size(header) {
        return None;
    }
    // Where the section opens in its item's content, which the
    // index carries for it.
    let skip = header.page_count as u32 * PAGE_RECORD_BYTES as u32;
    if file.seek_from_current(skip as i32).is_err() {
        return None;
    }
    let mut anchor = [0u8; PAGE_ANCHOR_BYTES];
    if read_exact_file(file, &mut anchor).is_err() {
        return None;
    }
    Some((header, u32::from_le_bytes(anchor)))
}

/// Rebuild a book index from the section files already on the card for one
/// layout.
///
/// For the flip and the flip back. The sections are one file per layout and
/// the index is one per book, so a reader who changes typography and changes
/// back still has their old pagination and has lost only the index naming it.
/// Rebuilding reads one header per section instead of re-parsing the EPUB.
///
/// A section prefix is not a book, and an abandoned walk leaves one that looks
/// finished: pagination suspends at spine boundaries, so its last section is
/// clean. Answers only for a set of whole sections, each matching this layout
/// and source, carrying the spine item a finished capture ended on through to
/// its end, with no section files past where the scan stopped. `None` leaves
/// the caller to build from the EPUB.
pub fn reindex_layout_from_sections<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    library: &mut ReaderStore,
) -> Option<u32>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let layout = library.layout_key();
    let want_config = layout::reader_layout_config(library.type_settings(), library.portrait());
    let want_font = library.custom_font_identity();
    let Some(final_spine) = captured_final_spine(root, owner, source_identity) else {
        cache_log!("cache: no finished capture, so nothing vouches for this layout's sections");
        return None;
    };
    library.book_sections.clear();
    let mut total_pages = 0u32;
    let mut ends_partial = false;
    let mut ends_spine = false;
    let mut prev_anchor: Option<ContentAnchor> = None;
    while !library.book_sections.is_full() {
        let ordinal = library.book_sections.len() as u16;
        let read = with_v2_section_file(root, owner, layout, ordinal, Mode::ReadOnly, |file| {
            read_reindex_section(file, source_identity, want_config, want_font)
        })
        .flatten();
        let Some((header, logical_offset)) = read else {
            break;
        };
        let anchor = ContentAnchor::at(header.spine, logical_offset);
        if prev_anchor.is_some_and(|prev| anchor < prev) {
            library.clear_book_index();
            return None;
        }
        prev_anchor = Some(anchor);
        if !library
            .book_sections
            .push(proto::cache::BookV2SectionRecord {
                section: ordinal,
                spine: header.spine,
                start_page: total_pages,
                page_count: header.page_count,
                partial: header.partial,
                logical_offset,
            })
        {
            library.clear_book_index();
            return None;
        }
        total_pages = total_pages.saturating_add(u32::from(header.page_count));
        ends_spine = header.ends_spine;
        // A partial section is the tail of a build that stopped. Nothing
        // follows it, and claiming otherwise would fence the reader in behind
        // a page count nothing will raise.
        if header.partial {
            ends_partial = true;
            break;
        }
    }
    let count = library.book_sections.len();
    if count == 0 || total_pages == 0 {
        library.book_sections.clear();
        return None;
    }
    if ends_partial {
        cache_log!("cache: this layout's sections end where a build stopped inside one");
        library.book_sections.clear();
        return None;
    }
    if library.book_sections.last().map(|s| s.spine) != Some(final_spine) {
        cache_log!("cache: this layout's sections stop short of the spine the book ends on");
        library.book_sections.clear();
        return None;
    }
    // Reaching the book's last spine item is not reaching the end of it. A
    // long item spans several sections, and the write of its last one can
    // fail with nothing behind the gap to give it away.
    if !ends_spine {
        cache_log!("cache: this layout's sections stop inside the spine the book ends on");
        library.book_sections.clear();
        return None;
    }
    // The scan stops at the first ordinal it cannot open, which a hole looks
    // exactly like. Anything past the gap is still on the card and still part
    // of the book.
    if layout_section_file_count(root, owner, layout) != Some(count) {
        cache_log!("cache: this layout has section files the scan did not reach");
        library.book_sections.clear();
        return None;
    }
    Some(total_pages)
}

/// Read-only check whether `type_settings` / `portrait` / `custom_font_identity`
/// can be served directly from cached SD metadata or complete section files
/// without re-parsing the EPUB or `CONT.BIN`. Never mutates disk or `ReaderStore`.
pub fn target_layout_is_cached<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    type_settings: display::font::TypeSettings,
    portrait: bool,
    custom_font_identity: u64,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let want_config = layout::reader_layout_config(type_settings, portrait);
    let layout = ui::reading::layout_key(type_settings, portrait);
    let book_labels_ok = {
        let Some(book_dir) = open_v2_book_dir(root, owner) else {
            return false;
        };
        let Ok(file) = book_dir.open_file_in_dir(CACHE_BOOK_FILE, Mode::ReadOnly) else {
            return false;
        };
        let mut header_bytes = [0u8; BOOK_V2_HEADER_BYTES];
        if read_exact_file(&file, &mut header_bytes).is_err() {
            return false;
        }
        let Ok(header) = decode_book_v2_header(&header_bytes) else {
            return false;
        };
        if header.source_hash != source_identity.0
            || header.source_size != source_identity.1
            || header.section_count as usize > MAX_BOOK_SECTIONS
            || !v2_toc_label_bounds_ok(&header)
        {
            return false;
        }
        if header.font_config == want_config
            && header.custom_font_identity == custom_font_identity
            && header.section_count > 0
            && header.total_pages > 0
            && !header.partial
            && header.resume_spine == 0
            && file.length() as usize == proto::cache::book_v2_cache_size(header)
        {
            let Ok(sections) = book_dir.open_dir(CACHE_SECTIONS_DIR) else {
                return false;
            };
            let mut prev_anchor: Option<ContentAnchor> = None;
            let mut expected_start_page = 0u32;
            let records_ok = read_records_batched(
                &file,
                BOOK_V2_SECTION_RECORD_BYTES,
                header.section_count as usize,
                |index, bytes| {
                    let Ok(record) = decode_book_v2_section(bytes) else {
                        return false;
                    };
                    if record.section as usize != index
                        || record.page_count == 0
                        || record.start_page != expected_start_page
                    {
                        return false;
                    }
                    let anchor = ContentAnchor::at(record.spine, record.logical_offset);
                    if prev_anchor.is_some_and(|prev| anchor < prev) {
                        return false;
                    }
                    prev_anchor = Some(anchor);
                    let mut name = String::<CACHE_SECTION_FILE_BYTES>::new();
                    section_file_name(layout, index as u16, &mut name);
                    let Ok(sec_file) = sections.open_file_in_dir(name.as_str(), Mode::ReadOnly)
                    else {
                        return false;
                    };
                    let Some((sec_header, sec_offset)) = read_reindex_section(
                        &sec_file,
                        source_identity,
                        want_config,
                        custom_font_identity,
                    ) else {
                        return false;
                    };
                    if sec_header.partial
                        || sec_header.page_count != record.page_count
                        || sec_header.spine != record.spine
                        || sec_offset != record.logical_offset
                    {
                        return false;
                    }
                    let Some(next_start) =
                        expected_start_page.checked_add(u32::from(record.page_count))
                    else {
                        return false;
                    };
                    expected_start_page = next_start;
                    true
                },
            );
            return records_ok
                && expected_start_page == header.total_pages
                && validate_v2_toc_and_labels(&file, &header)
                && count_layout_section_files(&sections, layout)
                    == Some(usize::from(header.section_count));
        }
        let toc_offset =
            BOOK_V2_HEADER_BYTES + header.section_count as usize * BOOK_V2_SECTION_RECORD_BYTES;
        if file.seek_from_start(toc_offset as u32).is_err() {
            return false;
        }
        validate_v2_toc_and_labels(&file, &header)
    };
    if !book_labels_ok {
        return false;
    }

    let Some(final_spine) = captured_final_spine(root, owner, source_identity) else {
        return false;
    };
    with_v2_sections_dir(root, owner, |sections| {
        let Some(sections) = sections else {
            return false;
        };
        let mut count = 0usize;
        let mut total_pages = 0u32;
        let mut last_spine: Option<u16> = None;
        let mut prev_anchor: Option<ContentAnchor> = None;
        let mut ends_spine = false;
        while count < MAX_BOOK_SECTIONS {
            let mut name = String::<CACHE_SECTION_FILE_BYTES>::new();
            section_file_name(layout, count as u16, &mut name);
            let Ok(file) = sections.open_file_in_dir(name.as_str(), Mode::ReadOnly) else {
                break;
            };
            let Some((header, logical_offset)) =
                read_reindex_section(&file, source_identity, want_config, custom_font_identity)
            else {
                break;
            };
            if header.partial {
                return false;
            }
            let anchor = ContentAnchor::at(header.spine, logical_offset);
            if prev_anchor.is_some_and(|prev| anchor < prev) {
                return false;
            }
            prev_anchor = Some(anchor);
            total_pages = total_pages.saturating_add(u32::from(header.page_count));
            last_spine = Some(header.spine);
            ends_spine = header.ends_spine;
            count += 1;
        }
        count > 0
            && total_pages > 0
            && last_spine == Some(final_spine)
            && ends_spine
            && count_layout_section_files(sections, layout) == Some(count)
    })
}

/// Clear one layout's pagination and the book index, leaving every other
/// layout's sections, the content cache, the TOC, the cover and the claim
/// alone. Reports whether everything it meant to remove is gone.
///
/// The narrow form of [`empty_cache_dir`], for the failure paths that have to
/// throw away a half-written index. Emptying the whole directory takes the
/// other layout's finished work as collateral, and takes `CONT.BIN` with it,
/// which turns the next open from a replay into a full re-parse of the EPUB.
///
/// Eviction wants [`evict_layout_sections`] instead: the index is one file for
/// the book, so taking it there would strand the layout that is staying.
///
/// Opens the directory through [`open_v2_book_dir_for_writer`], so a refused
/// settle leaves the layout in place and reports failure.
pub fn empty_layout_cache<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    layout: u8,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    let cache = match cache_root.open_dir(CACHE_V2_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    match cache.open_dir(owner.key) {
        Ok(_) => {}
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    }
    let Some(book) = open_v2_book_dir_for_writer(root, owner) else {
        return false;
    };
    let index_gone = match book.delete_entry_in_dir(CACHE_BOOK_FILE) {
        Ok(()) => true,
        Err(embedded_sdmmc::Error::NotFound) => true,
        Err(_) => false,
    };
    let sections_gone = match book.open_dir(CACHE_SECTIONS_DIR) {
        Ok(sections) => delete_layout_sections(&sections, layout),
        Err(embedded_sdmmc::Error::NotFound) => true,
        Err(_) => false,
    };
    index_gone && sections_gone
}

/// Delete every section file belonging to `layout`, in bounded batches, the
/// way the orphan prune does: the directory walk does not promise anything
/// about deleting while iterating.
fn delete_layout_sections<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sections: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    layout: u8,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    let max_passes = MAX_BOOK_SECTIONS.div_ceil(SECTION_SWEEP_BATCH) + 1;
    for _ in 0..max_passes {
        let mut names: heapless::Vec<String<SHORT_NAME_BYTES>, SECTION_SWEEP_BATCH> =
            heapless::Vec::new();
        if sections
            .iterate_dir(|entry| {
                if names.is_full() {
                    return ControlFlow::Break(());
                }
                if entry.attributes.is_directory() {
                    return ControlFlow::Continue(());
                }
                let mut name = String::<SHORT_NAME_BYTES>::new();
                if write!(name, "{}", entry.name).is_err() {
                    return ControlFlow::Continue(());
                }
                if proto::cache::section_file_is_layout(name.as_str(), layout) {
                    let _ = names.push(name);
                }
                ControlFlow::Continue(())
            })
            .is_err()
        {
            return false;
        }
        if names.is_empty() {
            return true;
        }
        for name in &names {
            if upload_store::remove_file_reclaiming_clusters(sections, name.as_str())
                == upload_store::RemoveStatus::Failed
            {
                return false;
            }
        }
    }
    false
}

pub fn empty_cache_dir<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // A directory that isn't there holds no cache; anything else going wrong
    // on the way in means we cannot say the cache is gone.
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    let cache = match cache_root.open_dir(CACHE_V2_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    let position_kept;
    let mut cleared = true;
    {
        let book = match cache.open_dir(key) {
            Ok(dir) => dir,
            Err(embedded_sdmmc::Error::NotFound) => return true,
            Err(_) => return false,
        };
        if !empty_book_dir_artifacts(root, &book) {
            cleared = false;
        }
        // The claim outlives the clear exactly as long as the positions it
        // vouches for: with them gone, the evidence has nothing left to
        // prove and the directory can be reclaimed; with them kept, the
        // claim stays, or the surviving place would become adoptable by a
        // full-hash twin.
        if !has_position_file(&book)
            && upload_store::remove_file_reclaiming_clusters(&book, proto::cache::CACHE_CLAIM_FILE)
                == upload_store::RemoveStatus::Failed
        {
            cleared = false;
        }
        // Everything above worked from a list of names. This is the part that
        // does not: it asks the directory what is actually left, which is the
        // only way to catch what the names never covered — a file from an
        // older layout, a `SECTIONS/` that refused to go, anything a future
        // format adds without teaching this function about it.
        cleared = cleared && book_dir_is_reclaimed(&book);
        // Everything above is re-derivable from the EPUB; the position is not.
        // POS*.BIN is the authoritative record of where the reader is in this
        // book, so it is never swept, and the directory holding it has to stay
        // as well. A book moved off the card and back keys to the same name and
        // size, so its place is still waiting when it returns.
        position_kept = has_position_file(&book);
    }
    if cleared && !position_kept {
        // Likewise the book handle: closed by the scope above, deletable here
        // with its chain.
        let _ = upload_store::remove_dir_reclaiming_clusters(&cache, key);
    }
    cleared
}

/// The section ordinal a `S<layout><###>.BIN` name encodes, when the name
/// belongs to `layout`. `None` for any other name, including one belonging to
/// a different layout.
///
/// Parsed rather than trusted: `SECTIONS/` is on removable media, so a name
/// that is not one of ours is left alone rather than miscounted into the
/// prune range. Another layout's files count as not ours, since a prune for
/// one layout must leave the others where they are.
fn section_ordinal_from_name(name: &str, layout: u8) -> Option<u16> {
    if !proto::cache::section_file_is_layout(name, layout) {
        return None;
    }
    // Over bytes throughout, for the reason `section_file_is_layout` gives:
    // one FAT byte past 0x7F turns into two here and moves every offset.
    let bytes = name.as_bytes();
    if bytes.len() < 10 || bytes.len() > 12 {
        return None;
    }
    let digits = bytes.get(3..bytes.len() - 4)?;
    if !digits.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let suffix = bytes.get(bytes.len() - 4..)?;
    if !suffix.eq_ignore_ascii_case(b".BIN") {
        return None;
    }
    let mut ordinal = 0u16;
    for digit in digits {
        ordinal = ordinal
            .checked_mul(10)?
            .checked_add(u16::from(digit - b'0'))?;
    }
    Some(ordinal)
}

/// Delete the section files a freshly published index no longer names.
///
/// Section files are keyed by section *ordinal* — a dense `0..count` counter
/// the walk assigns as it flushes, distinct from the spine index the record
/// also carries — so a rebuild producing fewer sections than the one before
/// it strands `S<count>..` on the card. Nothing references them:
/// `load_v2_section_by_global_page` indexes off BOOK.BIN. They are unreachable
/// but not free, and they survive until the whole cache directory is emptied.
///
/// No shipping setting reaches that state today. Sections split on content
/// volume — `flush_if_full` breaks on block and text capacity long before the
/// page-count bound — so re-flowing the same content produces the same count.
/// Measured on the X3 2026-08-04: one book at 1252, 763 and 708 pages across a
/// type-size change and an orientation flip held 79 sections throughout. What
/// *would* shrink the count is a change to the capacity constants themselves,
/// which re-derives fewer sections over the same content and strands the old
/// tail. This exists for that case; it is insurance, not a present-day leak.
///
/// It also takes old firmware's `S###.BIN` files, whatever `layout` is: no
/// index names them and no layout counts them, so nothing else frees them.
///
/// **Only ever call this with a final section count.** A suspended walk is
/// coming back to write more sections, and pruning against its provisional
/// count would delete the ones it is about to need.
///
/// Best effort by design: orphans are dead weight, not corruption, so a
/// failure here must not turn a successful publish into a failed one. It is
/// safe to run only *after* the new index is on the card — everything it
/// deletes is already unreachable from the index a reader could be holding.
///
/// Returns how many files it removed.
fn prune_orphan_sections_in<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sections: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    layout: u8,
    keep_count: u16,
) -> usize
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    let mut removed = 0usize;
    // Same shape as `empty_sections_dir`: collect a bounded batch by listing,
    // delete it, and list again, because deleting while iterating is not
    // something the directory walk promises. The spare pass proves the tail
    // is gone rather than merely out of budget. The population is one
    // layout's orphans plus every old firmware name.
    let max_passes = (MAX_BOOK_SECTIONS + proto::cache::MAX_LEGACY_SECTION_FILES)
        .div_ceil(SECTION_SWEEP_BATCH)
        + 1;
    for _ in 0..max_passes {
        let mut names: heapless::Vec<String<SHORT_NAME_BYTES>, SECTION_SWEEP_BATCH> =
            heapless::Vec::new();
        if sections
            .iterate_dir(|entry| {
                // A full batch is this pass's whole quota; the next pass
                // starts the scan again and picks up the rest.
                if names.is_full() {
                    return ControlFlow::Break(());
                }
                if entry.attributes.is_directory() {
                    return ControlFlow::Continue(());
                }
                let mut name = String::<SHORT_NAME_BYTES>::new();
                if write!(name, "{}", entry.name).is_err() {
                    return ControlFlow::Continue(());
                }
                let orphan = match section_ordinal_from_name(name.as_str(), layout) {
                    Some(ordinal) => ordinal >= keep_count,
                    None => proto::cache::is_legacy_section_file(name.as_str()),
                };
                if orphan {
                    let _ = names.push(name);
                }
                ControlFlow::Continue(())
            })
            .is_err()
        {
            return removed;
        }
        if names.is_empty() {
            return removed;
        }
        // Attempt every name in the batch, including those after a failure.
        // `remove_file_reclaiming_clusters` unlinks the directory entry before
        // freeing its chain. An interrupted delete can leave a listed file or
        // a partly reclaimed, unlinked chain, but says nothing about whether
        // the next file can be deleted. Fault tests inject one refused write
        // followed by successful writes. Stopping at the first failure could
        // strand the rest until another completed rebuild, which may never occur.
        let mut progressed = false;
        for name in &names {
            if upload_store::remove_file_reclaiming_clusters(sections, name.as_str())
                != upload_store::RemoveStatus::Failed
            {
                removed += 1;
                progressed = true;
            }
        }
        if !progressed {
            // A pass that took nothing is where best-effort stops. The listing
            // is deterministic, so the next pass would collect the same names
            // and refuse them again; this is the bound on a card that really
            // has stopped accepting deletes, while a pass that took anything
            // still earns the failures beside it one more attempt.
            return removed;
        }
    }
    removed
}

/// [`prune_orphan_sections_in`], opening the book's `SECTIONS/` directory.
pub fn prune_orphan_sections<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    layout: u8,
    keep_count: u16,
) -> usize
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_sections_dir_for_writer(root, owner, |sections| match sections {
        Some(sections) => prune_orphan_sections_in(sections, layout, keep_count),
        None => 0,
    })
}

/// Delete every file in an opened `SECTIONS/` directory, by listing rather
/// than by generated name. Returns false if any delete failed or the directory
/// still had entries after the pass budget — either way the caller must not
/// report the cache as cleared.
fn empty_sections_dir<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sections: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    // Everything the directory can hold, under every resident layout and the
    // old firmware's names; the spare pass is what proves the directory came
    // back empty rather than merely running out of budget.
    let max_passes = MAX_SECTION_DIR_FILES.div_ceil(SECTION_SWEEP_BATCH) + 1;
    for _ in 0..max_passes {
        let mut names: heapless::Vec<String<SHORT_NAME_BYTES>, SECTION_SWEEP_BATCH> =
            heapless::Vec::new();
        // Something this pass could not take. It keeps the walk going (there
        // may still be files worth deleting) but a pass that ends with the
        // directory non-empty must not read as emptied.
        let mut blocked = false;
        if sections
            .iterate_dir(|entry| {
                let mut name = String::<SHORT_NAME_BYTES>::new();
                if write!(name, "{}", entry.name).is_err() {
                    // A name this pass cannot reproduce is a name it cannot
                    // delete; say so rather than silently leaving it.
                    blocked = true;
                    return ControlFlow::Continue(());
                }
                if name.as_str() == "." || name.as_str() == ".." {
                    return ControlFlow::Continue(());
                }
                if entry.attributes.is_directory() {
                    // Nothing here writes directories. Whatever it is, this
                    // pass cannot delete it, and skipping it silently was how
                    // a `SECTIONS/` holding only a subdirectory reported
                    // itself emptied.
                    blocked = true;
                    return ControlFlow::Continue(());
                }
                if names.push(name).is_err() {
                    blocked = true;
                }
                ControlFlow::Continue(())
            })
            .is_err()
        {
            return false;
        }
        if names.is_empty() {
            return !blocked;
        }
        for name in &names {
            if upload_store::remove_file_reclaiming_clusters(sections, name.as_str())
                == upload_store::RemoveStatus::Failed
            {
                return false;
            }
        }
    }
    false
}

/// The files a cleared cache is allowed to keep: the reading position, in
/// either the durable A/B pair or the legacy single file.
fn is_kept_after_clear(name: &str) -> bool {
    POSITION_GENERATIONS
        .iter()
        .chain(core::iter::once(&POSITION_FILE))
        .chain(core::iter::once(&proto::cache::CACHE_CLAIM_FILE))
        .any(|kept| name.eq_ignore_ascii_case(kept))
}

/// Whether the book's cache directory holds nothing but its reading position.
///
/// This is what success is reported on. The deletes above name what they
/// expect to find; this asks what is really there, so a clear cannot claim to
/// have reclaimed a directory it left occupied.
fn book_dir_is_reclaimed<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    let mut reclaimed = true;
    let walked = book.iterate_dir(|entry| {
        let mut name = String::<SHORT_NAME_BYTES>::new();
        if write!(name, "{}", entry.name).is_err() {
            reclaimed = false;
            return ControlFlow::Break(());
        }
        if name.as_str() == "." || name.as_str() == ".." {
            return ControlFlow::Continue(());
        }
        // A surviving `SECTIONS/` lands here too: it is not a position file,
        // so it fails the check like any other leftover.
        if !is_kept_after_clear(name.as_str()) {
            reclaimed = false;
            // One leftover settles the question.
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    walked.is_ok() && reclaimed
}

/// Whether a book's cache directory still holds a reading position, in either
/// the durable A/B pair or the legacy single file.
fn has_position_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    POSITION_GENERATIONS
        .iter()
        .chain(core::iter::once(&POSITION_FILE))
        .any(|name| book.open_file_in_dir(*name, Mode::ReadOnly).is_ok())
}

#[expect(clippy::too_many_arguments)] // The index's own field set: identity, shape, and the resume cursor, all caller-owned
pub fn write_v2_book_index<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    total_pages: u32,
    sections: &crate::store::SectionTable,
    library: &ReaderStore,
    partial: bool,
    // The spine item a suspended progressive build will walk next, or `0`
    // when nothing is still building this index. See
    // [`proto::cache::BookV2Header::resume_spine`] — it is what stops an
    // abandoned build's index from capping the book forever.
    resume_spine: u16,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // A fresh image-only book opened in Suppress has a complete content
    // capture, labels and TOC but no readable sections. Its metadata-only
    // BOOK.BIN lets a later Display open replay CONT.BIN without reparsing
    // the EPUB. The normal index loader still rejects zero-page indexes.
    let replay_metadata_only = total_pages == 0
        && sections.is_empty()
        && library.type_settings().suppress_images
        && library.book_has_images()
        && !partial
        && resume_spine == 0;
    if !replay_metadata_only && (total_pages == 0 || sections.is_empty()) {
        return false;
    }
    if ensure_v2_cache_dirs(root, owner).is_err() {
        return false;
    }
    with_v2_book_file(root, owner, Mode::ReadWriteCreateOrTruncate, |file| {
        let toc_count = library
            .toc_count
            .min(MAX_SD_TOC_ITEMS)
            .min(u16::MAX as usize);
        let title_text_bytes = library.title.len().min(64) as u32;
        let author_text_bytes = library.author.len().min(64) as u32;
        let header = BookV2Header {
            source_hash: source_identity.0,
            source_size: source_identity.1,
            total_pages,
            section_count: sections.len().min(u16::MAX as usize) as u16,
            spine_count: sections
                .iter()
                .map(|section| section.spine as usize + 1)
                .max()
                .unwrap_or(0)
                .min(u16::MAX as usize) as u16,
            toc_count: toc_count as u16,
            toc_text_bytes: library
                .toc_text_len
                .min(MAX_SD_TOC_TEXT_BYTES)
                .min(u32::MAX as usize) as u32,
            title_text_bytes,
            author_text_bytes,
            viewport_width: 800,
            viewport_height: 480,
            font_config: layout::reader_layout_config(library.type_settings(), library.portrait()),
            custom_font_identity: library.custom_font_identity(),
            partial,
            resume_spine,
            has_images: library.book_has_images(),
        };
        let mut bytes = [0u8; BOOK_V2_HEADER_BYTES];
        if encode_book_v2_header(header, &mut bytes).is_err() {
            return false;
        }
        let mut stage = WriteStage::new(file);
        if stage.push(&bytes).is_err() {
            return false;
        }
        let mut record_bytes = [0u8; BOOK_V2_SECTION_RECORD_BYTES];
        for section in sections.iter() {
            if encode_book_v2_section(section, &mut record_bytes).is_err()
                || stage.push(&record_bytes).is_err()
            {
                return false;
            }
        }
        let mut toc_bytes = [0u8; TOC_RECORD_BYTES];
        for record in library.toc.iter().take(toc_count).copied() {
            if encode_toc(record, &mut toc_bytes).is_err() || stage.push(&toc_bytes).is_err() {
                return false;
            }
        }
        stage
            .push(&library.toc_text[..header.toc_text_bytes as usize])
            .is_ok()
            && stage
                .push(&library.title.as_bytes()[..header.title_text_bytes as usize])
                .is_ok()
            && stage
                .push(&library.author.as_bytes()[..header.author_text_bytes as usize])
                .is_ok()
            && stage.flush().is_ok()
    })
    .unwrap_or(false)
}

fn toc_record_fits_text(record: proto::cache::TocRecord, text_bytes: u32) -> bool {
    range_fits(record.title_offset, record.title_len, text_bytes)
        && range_fits(record.href_offset, record.href_len, text_bytes)
        && range_fits(record.anchor_offset, record.anchor_len, text_bytes)
}

fn range_fits(offset: u32, len: u16, text_bytes: u32) -> bool {
    offset
        .checked_add(len as u32)
        .map(|end| end <= text_bytes)
        .unwrap_or(false)
}

pub fn load_v2_section_by_global_page<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    global_page: u32,
    library: &mut ReaderStore,
) -> CacheLoadResult
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(section) = library.section_for_global_page(global_page) else {
        return CacheLoadResult::Miss;
    };
    let mut result = load_v2_section_cache(
        root,
        owner,
        library.layout_key(),
        source_identity,
        section.section,
        section.spine,
        section.page_count as usize,
        library,
    );
    // The file must be the section this index describes, not one of the same
    // name: the layout key leaves line spacing out, and another spacing's
    // build cuts mid-item sections at other page breaks.
    if let CacheLoadResult::Hit { pages, .. } = result {
        let starts_here = library
            .page_anchor(0)
            .is_some_and(|anchor| anchor.offset == section.logical_offset);
        if !starts_here || pages != usize::from(section.page_count) {
            result = CacheLoadResult::Invalid;
        }
    }
    if let CacheLoadResult::Hit { pages, repaginated } = result {
        library.set_current_section_range(section.start_page, pages);
        if repaginated {
            let _ = write_v2_section_cache(
                root,
                owner,
                library.layout_key(),
                source_identity,
                section.section,
                library,
            );
        }
    }
    result
}

fn open_or_make_dir<
    'a,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    parent: &'a Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> Result<Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match parent.open_dir(name) {
        Ok(dir) => Ok(dir),
        Err(_) => {
            let _ = parent.make_dir_in_dir(name);
            parent.open_dir(name).map_err(|_| ())
        }
    }
}

// The section's identity is spread across its arguments: which book, which
// layout, which bytes, which section, and where to put it.
#[expect(clippy::too_many_arguments)]
pub(crate) fn load_v2_section_cache<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    layout_key: u8,
    source_identity: (u32, u32),
    section: u16,
    expected_spine: u16,
    target_pages: usize,
    library: &mut ReaderStore,
) -> CacheLoadResult
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_section_file(root, owner, layout_key, section, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; SECTION_V2_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return CacheLoadResult::Invalid;
        }
        let Ok(header) = decode_section_v2_header(&header_bytes) else {
            return CacheLoadResult::Invalid;
        };
        if header.source_hash != source_identity.0
            || header.source_size != source_identity.1
            || header.spine != expected_spine
        {
            return CacheLoadResult::Invalid;
        }
        let expected_config =
            layout::reader_layout_config(library.type_settings(), library.portrait());
        if header.custom_font_identity != library.custom_font_identity() {
            return CacheLoadResult::Invalid;
        }
        // Cached blocks are pre-wrapped lines: they survive a spacing
        // change (heights re-walk below) but not a size change, which
        // alters every wrap point and needs the full EPUB rebuild.
        if header.font_config & !0b11 != expected_config & !0b11 {
            return CacheLoadResult::Invalid;
        }
        let layout_matches = header.font_config == expected_config;
        // A section that fills mid-item ends at a page break, which spacing
        // moves, so only one that ends its spine item holds the same text.
        // A section built with a failed kerning read is never reused at
        // another spacing either.
        if !layout_matches && (!header.ends_spine || header.degraded) {
            return CacheLoadResult::Invalid;
        }
        if !load_v2_section_body(file, header, library) {
            return CacheLoadResult::Invalid;
        }
        if !layout_matches {
            layout::rebuild_page_index(library);
        }
        let pages = library.page_count;
        if pages < target_pages {
            CacheLoadResult::TooShort { pages }
        } else {
            CacheLoadResult::Hit {
                pages,
                repaginated: !layout_matches,
            }
        }
    })
    .unwrap_or(CacheLoadResult::Miss)
}

pub(crate) fn write_v2_section_cache<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    layout_key: u8,
    source_identity: (u32, u32),
    section: u16,
    library: &ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if ensure_v2_cache_dirs(root, owner).is_err() {
        cache_log!("cache: v2 ensure dirs failed key={}", owner.key);
        return false;
    }
    with_v2_section_file(
        root,
        owner,
        layout_key,
        section,
        Mode::ReadWriteCreateOrTruncate,
        |file| write_v2_section_body(file, source_identity, library.cached_spine, library),
    )
    .unwrap_or_else(|| {
        cache_log!(
            "cache: v2 open section failed key={} section={}",
            owner.key,
            section
        );
        false
    })
}

/// Open the book's SECTIONS directory once and run `f` with it, so a whole
/// build writes tens of section files without re-walking the four-level
/// cache chain per section. Directory creation failure passes `None`: the
/// build still runs, every section write reports failure, and the book is
/// marked partial — the same degraded path as before.
pub fn with_v2_sections_dir<
    R,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    f: impl for<'a> FnOnce(Option<&Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>) -> R,
) -> R
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // One handle walks the chain via change_dir, so the whole build holds a
    // single directory slot instead of the four-level ladder. The caller is
    // responsible for `ensure_v2_cache_dirs` when the tree might not exist
    // yet (the full build runs it once up front); a missing tree lands in
    // the `f(None)` fallback like any other open failure.
    let Some(mut dir) = open_v2_book_dir(root, owner) else {
        return f(None);
    };
    if dir.change_dir(CACHE_SECTIONS_DIR).is_err() {
        return f(None);
    }
    f(Some(&dir))
}

/// [`with_v2_sections_dir`] for a caller that writes, truncates or reclaims
/// in `SECTIONS/`, so an unsettled carry is settled first.
pub fn with_v2_sections_dir_for_writer<
    R,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    f: impl for<'a> FnOnce(Option<&Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>) -> R,
) -> R
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // One handle walks the chain via change_dir, so the whole build holds a
    // single directory slot instead of the four-level ladder. The caller is
    // responsible for `ensure_v2_cache_dirs` when the tree might not exist
    // yet (the full build runs it once up front); a missing tree lands in
    // the `f(None)` fallback like any other open failure.
    let Some(mut dir) = open_v2_book_dir_for_writer(root, owner) else {
        return f(None);
    };
    if dir.change_dir(CACHE_SECTIONS_DIR).is_err() {
        return f(None);
    }
    f(Some(&dir))
}

/// Write one section file into an already-open SECTIONS directory — the
/// per-section body of `write_v2_section_cache` without the per-call
/// directory walk.
pub fn write_v2_section_cache_in<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sections: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source_identity: (u32, u32),
    section: u16,
    library: &ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut name = String::<CACHE_SECTION_FILE_BYTES>::new();
    section_file_name(library.layout_key(), section, &mut name);
    match sections.open_file_in_dir(name.as_str(), Mode::ReadWriteCreateOrTruncate) {
        Ok(file) => write_v2_section_body(&file, source_identity, library.cached_spine, library),
        Err(_) => {
            cache_log!("cache: v2 open section failed section={}", section);
            false
        }
    }
}

/// What a book directory's claim says about one owner.
pub enum ClaimState {
    /// An active claim names this owner.
    MineActive,
    /// A claim naming this owner that a sweep released after the book left
    /// the card. The returning owner resumes the directory and the
    /// positions the evidence proves are its own.
    MineReleased,
    /// A well-formed active claim names another book: a full-hash twin
    /// holds the directory, and nothing here may read or write it.
    OtherActive,
    /// Another book's claim, released after its owner left the card.
    /// Adoptable, but the surviving positions are provably not the
    /// adopter's and go with the adoption.
    OtherReleased,
    /// No claim, or bytes that are not a claim at all. A writer repairs
    /// this by emptying the directory, positions included since nothing
    /// vouches for them, and claiming it; a reader treats it as a miss.
    Unclaimed,
    /// The card would not answer an open or a read. Failure to read the
    /// claim is not evidence that there is no owner, so a writer refuses
    /// rather than adopts, and a reader misses.
    Fault,
}

/// Why a writer was refused the directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimDenied {
    /// Another book's active claim holds the key. Deliberate and durable:
    /// retrying without the card changing cannot help, and callers must not
    /// treat it like a card fault.
    Foreign,
    /// The card would not answer, or a write failed. Retryable.
    Fault,
}

/// Delete the position files in an open book directory: the A/B pair and
/// the legacy single file. Only claim adoption does this, and only because
/// the surviving place provably or unprovably belongs to somebody else.
fn remove_position_files<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut cleared = true;
    for name in POSITION_GENERATIONS
        .iter()
        .chain(core::iter::once(&POSITION_FILE))
    {
        if upload_store::remove_file_reclaiming_clusters(book, name)
            == upload_store::RemoveStatus::Failed
        {
            cleared = false;
        }
    }
    cleared
}

/// Read the claim of an already-open book directory against one owner.
fn book_dir_claim<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> ClaimState
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = match book.open_file_in_dir(proto::cache::CACHE_CLAIM_FILE, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return ClaimState::Unclaimed,
        Err(_) => return ClaimState::Fault,
    };
    let stored_len = file.length() as usize;
    if stored_len > proto::cache::CACHE_CLAIM_MAX_BYTES {
        // Readable and absurd: not a claim, like any other alien bytes.
        return ClaimState::Unclaimed;
    }
    let mut bytes = [0u8; proto::cache::CACHE_CLAIM_MAX_BYTES];
    if read_exact_file(&file, &mut bytes[..stored_len]).is_err() {
        return ClaimState::Fault;
    }
    match proto::cache::read_cache_claim(&bytes[..stored_len], owner.root, owner.locator) {
        proto::cache::CacheClaimReading::MineActive => ClaimState::MineActive,
        proto::cache::CacheClaimReading::MineReleased => ClaimState::MineReleased,
        proto::cache::CacheClaimReading::OtherActive => ClaimState::OtherActive,
        proto::cache::CacheClaimReading::OtherReleased => ClaimState::OtherReleased,
        proto::cache::CacheClaimReading::Invalid => ClaimState::Unclaimed,
    }
}

/// What is stored in an open directory's claim file.
///
/// Three-valued on purpose. A card that would not answer is not the same
/// thing as a directory with no claim, and collapsing them into one absence
/// is how a rewrite comes to erase the evidence it was meant to preserve: a
/// single failed read would look exactly like a claim that had none.
// One decoded claim beside two empty variants, so the enum is the size of a
// locator. The same trade `DirClaimant` makes and for the same reason: one
// instance lives briefly on a shallow frame, not in a collection.
#[allow(clippy::large_enum_variant)]
enum StoredClaim {
    /// A well-formed claim, decoded.
    Present {
        root: proto::library_path::BookRoot,
        locator: String<{ proto::library_path::MAX_PATH_BYTES }>,
        released: bool,
        evidence: proto::cache::CacheEvidence,
    },
    /// No claim file, or bytes that are not a claim.
    Absent,
    /// The card would not answer. Evidence of nothing.
    Fault,
}

/// Read an open directory's claim file.
fn read_stored_claim<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> StoredClaim
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = match book.open_file_in_dir(proto::cache::CACHE_CLAIM_FILE, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return StoredClaim::Absent,
        Err(_) => return StoredClaim::Fault,
    };
    let stored_len = file.length() as usize;
    if stored_len > proto::cache::CACHE_CLAIM_MAX_BYTES {
        return StoredClaim::Absent;
    }
    let mut bytes = [0u8; proto::cache::CACHE_CLAIM_MAX_BYTES];
    if read_exact_file(&file, &mut bytes[..stored_len]).is_err() {
        return StoredClaim::Fault;
    }
    match proto::cache::decode_cache_claimant(&bytes[..stored_len]) {
        Some(claim) => {
            let mut locator = String::new();
            if locator.push_str(claim.locator).is_err() {
                return StoredClaim::Absent;
            }
            StoredClaim::Present {
                root: claim.root,
                locator,
                released: claim.released,
                evidence: claim.evidence,
            }
        }
        None => StoredClaim::Absent,
    }
}

/// Claim an open book directory for this owner: write the claim file so
/// every later access can prove whose directory it is.
fn write_book_dir_claim<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    book: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    released: bool,
    evidence: Option<&proto::cache::CacheEvidence>,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // Every other claim write is about ownership, not about what the file is,
    // and must leave the evidence where it found it. A position write that
    // quietly erased the chain would take a later move's only witness with it.
    //
    // A card that would not answer is refused rather than read as a claim
    // with no evidence: that reading would let one transient read failure
    // destroy the witness during the very rewrite meant to preserve it.
    let carried;
    let evidence = match evidence {
        Some(evidence) => evidence,
        None => {
            carried = match read_stored_claim(book) {
                StoredClaim::Present { evidence, .. } => evidence,
                StoredClaim::Absent => proto::cache::CacheEvidence::default(),
                StoredClaim::Fault => return Err(()),
            };
            &carried
        }
    };
    let mut bytes = [0u8; proto::cache::CACHE_CLAIM_MAX_BYTES];
    let len =
        proto::cache::encode_cache_claim(owner.root, owner.locator, released, evidence, &mut bytes)
            .ok_or(())?;
    {
        let file = book
            .open_file_in_dir(
                proto::cache::CACHE_CLAIM_FILE,
                Mode::ReadWriteCreateOrTruncate,
            )
            .map_err(|_| ())?;
        file.write(&bytes[..len]).map_err(|_| ())?;
    }
    // Read it back, the way every other durable write here does, and compare
    // the whole claim rather than the evidence alone. A torn claim leaves the
    // position it gates on the card and unreadable, and evidence alone cannot
    // see that: a release keeps its evidence identical by design, so an
    // evidence-only check passes whether or not the released bit landed.
    //
    // Comparing the owner and the state is defensive rather than pinned. No
    // fault this layer models leaves the previous claim standing intact after
    // a write reports success, because the open truncates before the write,
    // so the reachable failures are a torn file or an outright error. The
    // check costs one comparison and does not depend on that staying true.
    match read_stored_claim(book) {
        StoredClaim::Present {
            root,
            locator,
            released: stored_released,
            evidence: stored_evidence,
        } => (root == owner.root
            && locator.as_str() == owner.locator
            && stored_released == released
            && stored_evidence == *evidence)
            .then_some(())
            .ok_or(()),
        StoredClaim::Absent | StoredClaim::Fault => Err(()),
    }
}

/// Open the book's cache directory (`READER/CACHE2/<key>`) with one handle,
/// walked by `open_book_dir_by_key`. Opening a directory another walk also
/// passes through is fine: this embedded-sdmmc rev allows duplicate directory
/// opens (directories hold no cached state); only deleting an open directory
/// errors.
///
/// The directory is handed back only when its claim names this owner: the
/// key and every artifact identity are 32-bit hashes two legal books can
/// share, and the claim is what keeps a full-hash twin from reading the
/// other book's cache. An unclaimed directory is a miss here; only
/// [`claim_v2_book_dir`] may adopt one.
pub fn open_v2_book_dir<
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'v Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Option<Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    open_v2_book_dir_checked(root, owner).ok().flatten()
}

/// [`open_v2_book_dir`] for a caller that acts on a miss: `Ok(None)` is a
/// directory that is not there or not this book's, and `Err` a card that
/// would not say.
fn open_v2_book_dir_checked<
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'v Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Result<Option<Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(dir) = open_book_dir_by_key(root, owner.key)? else {
        return Ok(None);
    };
    match book_dir_claim(&dir, owner) {
        ClaimState::MineActive => Ok(Some(dir)),
        ClaimState::Fault => Err(()),
        // A released mine holds no artifacts (the release emptied them);
        // everything else is not this book's. All of it is a miss, and the
        // build path re-claims.
        ClaimState::MineReleased
        | ClaimState::OtherActive
        | ClaimState::OtherReleased
        | ClaimState::Unclaimed => Ok(None),
    }
}

/// [`open_v2_book_dir`] for a caller that truncates or reclaims, after
/// settling any unsettled carry. Every delete or truncate under a claimed
/// directory goes through here, [`open_v2_book_dir_for_writer_checked`] or
/// [`claim_v2_book_dir`]. `None` for a miss or a card that would not settle.
pub fn open_v2_book_dir_for_writer<
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'v Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Option<Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    open_v2_book_dir_for_writer_checked(root, owner)
        .ok()
        .flatten()
}

/// [`open_v2_book_dir_for_writer`] for a caller that acts on a miss:
/// `Ok(None)` is a directory that is not there or not this book's, and `Err`
/// a card that would not say or would not settle.
#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and every caller only branches on success.
pub fn open_v2_book_dir_for_writer_checked<
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'v Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Result<Option<Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(dir) = open_v2_book_dir_checked(root, owner)? else {
        return Ok(None);
    };
    settle_markers_for_writer(root, &dir, owner.key)?;
    Ok(Some(dir))
}

/// Open, creating if needed, the book's cache directory as a writer: verify
/// or establish the claim. A directory claimed by another book is refused,
/// so a full-hash twin cannot overwrite the holder's cache; the refused
/// book still reads, it just keeps nothing on the card while the twin
/// holds the key. An unclaimed directory is emptied of cache artifacts
/// before it is claimed, so a repaired or torn claim can never assert over
/// another book's leftovers. Positions survive the emptying, as they do
/// everywhere.
pub fn claim_v2_book_dir<
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'v Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> Result<Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, ClaimDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    claim_v2_book_dir_settling(root, owner, true)
}

/// [`claim_v2_book_dir`], choosing whether this book's own directory settles
/// its carry markers. Only a caller that writes the claim and position files,
/// which a carry does not move, may pass `false`.
fn claim_v2_book_dir_settling<
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &'v Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    settle: bool,
) -> Result<Directory<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, ClaimDenied>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    {
        let cache_root = open_or_make_dir(root, CACHE_ROOT_DIR).map_err(|_| ClaimDenied::Fault)?;
        let cache = open_or_make_dir(&cache_root, CACHE_V2_DIR).map_err(|_| ClaimDenied::Fault)?;
        let _ = open_or_make_dir(&cache, owner.key).map_err(|_| ClaimDenied::Fault)?;
    }
    // Re-walk with one handle borrowing only the root, like
    // `open_v2_book_dir`, so the directory can be handed back.
    let mut book = root
        .open_dir(CACHE_ROOT_DIR)
        .map_err(|_| ClaimDenied::Fault)?;
    book.change_dir(CACHE_V2_DIR)
        .map_err(|_| ClaimDenied::Fault)?;
    book.change_dir(owner.key).map_err(|_| ClaimDenied::Fault)?;
    match book_dir_claim(&book, owner) {
        ClaimState::MineActive => {
            if settle {
                settle_markers_for_writer(root, &book, owner.key)
                    .map_err(|_| ClaimDenied::Fault)?;
            }
            Ok(book)
        }
        // The sweep retired this directory while its owner was off the
        // card; the owner is back. Reactivating resumes the positions the
        // claim proves are its own.
        ClaimState::MineReleased => {
            write_book_dir_claim(&book, owner, false, None).map_err(|_| ClaimDenied::Fault)?;
            if settle {
                settle_markers_for_writer(root, &book, owner.key)
                    .map_err(|_| ClaimDenied::Fault)?;
            }
            Ok(book)
        }
        ClaimState::OtherActive => Err(ClaimDenied::Foreign),
        // Adoptable, but the surviving positions provably belong to the
        // departed owner, and adopting a place in another book is the
        // wrong-book failure this whole layer exists to refuse. They go
        // with the adoption.
        ClaimState::OtherReleased => {
            if !empty_book_dir_artifacts(root, &book) || !remove_position_files(&book) {
                return Err(ClaimDenied::Fault);
            }
            write_book_dir_claim(&book, owner, false, None).map_err(|_| ClaimDenied::Fault)?;
            Ok(book)
        }
        // No evidence at all. Rebuildables go as before, and surviving
        // positions are ambiguous evidence nobody may adopt: with a claim
        // torn, whose they were is exactly the question that cannot be
        // answered.
        ClaimState::Unclaimed => {
            if !empty_book_dir_artifacts(root, &book) || !remove_position_files(&book) {
                return Err(ClaimDenied::Fault);
            }
            write_book_dir_claim(&book, owner, false, None).map_err(|_| ClaimDenied::Fault)?;
            Ok(book)
        }
        // Failure to read the claim is not evidence that there is no owner.
        ClaimState::Fault => Err(ClaimDenied::Fault),
    }
}

/// What a cache directory's claim says, read by key alone: for the sweep,
/// which has no expected owner and must ask who is there.
// The 257-byte locator dwarfs the other variants by design: it is the
// answer the sweep asked for, and one instance lives briefly on a shallow
// sweep frame, not in a collection.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum DirClaimant {
    /// A well-formed claim; whether it was released, and who holds it.
    Claimed {
        root: proto::library_path::BookRoot,
        locator: String<{ proto::library_path::MAX_PATH_BYTES }>,
        released: bool,
        /// What the claim records about the physical file: the bytes a
        /// book's first open reads, which the scan's move search matches a
        /// departed copy by. Empty for a book nobody has opened long
        /// enough, and for a claim written before the field existed.
        evidence: proto::cache::CacheEvidence,
    },
    /// No claim, or bytes that are not one: the pre-claim compatibility
    /// shape, swept by identity as before.
    Unclaimed,
    /// The card would not answer. Not evidence; the sweep leaves the
    /// directory alone.
    Fault,
}

/// Read who claims `READER/CACHE2/<key>`, if anyone.
pub fn read_book_dir_claimant<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> DirClaimant
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut dir = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return DirClaimant::Unclaimed,
        Err(_) => return DirClaimant::Fault,
    };
    if let Err(error) = dir
        .change_dir(CACHE_V2_DIR)
        .and_then(|()| dir.change_dir(key))
    {
        return match error {
            embedded_sdmmc::Error::NotFound => DirClaimant::Unclaimed,
            _ => DirClaimant::Fault,
        };
    }
    let file = match dir.open_file_in_dir(proto::cache::CACHE_CLAIM_FILE, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return DirClaimant::Unclaimed,
        Err(_) => return DirClaimant::Fault,
    };
    let stored_len = file.length() as usize;
    if stored_len > proto::cache::CACHE_CLAIM_MAX_BYTES {
        return DirClaimant::Unclaimed;
    }
    let mut bytes = [0u8; proto::cache::CACHE_CLAIM_MAX_BYTES];
    if read_exact_file(&file, &mut bytes[..stored_len]).is_err() {
        return DirClaimant::Fault;
    }
    match proto::cache::decode_cache_claimant(&bytes[..stored_len]) {
        Some(claim) => {
            let mut locator = String::new();
            if locator.push_str(claim.locator).is_err() {
                return DirClaimant::Unclaimed;
            }
            DirClaimant::Claimed {
                root: claim.root,
                locator,
                released: claim.released,
                evidence: claim.evidence,
            }
        }
        None => DirClaimant::Unclaimed,
    }
}

/// Release a directory's claim: the sweep found its owner gone from the
/// card. The claim is rewritten, not deleted, so it keeps naming the owner:
/// a returning owner resumes its positions, and any other adopter knows the
/// surviving place is not its own. True when the release landed.
pub fn release_book_dir_claim<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    key: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let DirClaimant::Claimed {
        root: claim_root,
        locator,
        released,
        evidence,
    } = read_book_dir_claimant(root, key)
    else {
        return false;
    };
    if released {
        return true;
    }
    let Ok(mut dir) = root.open_dir(CACHE_ROOT_DIR) else {
        return false;
    };
    if dir.change_dir(CACHE_V2_DIR).is_err() || dir.change_dir(key).is_err() {
        return false;
    }
    let owner = proto::cache::CacheOwner {
        key,
        root: claim_root,
        locator: locator.as_str(),
    };
    // Hand back the evidence already in hand rather than letting the write
    // read it again: a second read is a second chance to lose it.
    write_book_dir_claim(&dir, &owner, true, Some(&evidence)).is_ok()
}

/// What a directory's claim says about one expected owner, for callers
/// outside this module that gate destructive operations: the row-selected
/// cache clear, most of all.
pub fn cache_dir_claim<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) -> ClaimState
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut dir = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return ClaimState::Unclaimed,
        Err(_) => return ClaimState::Fault,
    };
    if let Err(error) = dir
        .change_dir(CACHE_V2_DIR)
        .and_then(|()| dir.change_dir(owner.key))
    {
        return match error {
            embedded_sdmmc::Error::NotFound => ClaimState::Unclaimed,
            _ => ClaimState::Fault,
        };
    }
    book_dir_claim(&dir, owner)
}

/// Open the book's `CONT.BIN` (settings-independent content cache) and run
/// `f` with it.
pub fn with_v2_content_file<
    R,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    mode: Mode,
    f: impl for<'a> FnOnce(&File<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>) -> R,
) -> Option<R>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let dir = if matches!(mode, Mode::ReadOnly) {
        open_v2_book_dir(root, owner)?
    } else {
        open_v2_book_dir_for_writer(root, owner)?
    };
    let file = dir.open_file_in_dir(CACHE_CONTENT_FILE, mode).ok()?;
    Some(f(&file))
}

/// Delete the book's `CONT.BIN`. Failures are ignored — a stale or corrupt
/// content cache is only ever an accelerator, and the next full build
/// recreates it.
pub fn delete_v2_content_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(dir) = open_v2_book_dir_for_writer(root, owner) else {
        return;
    };
    let _ = upload_store::remove_file_reclaiming_clusters(&dir, CACHE_CONTENT_FILE);
}

/// Captures the build's `push_block` stream into `<key>/CONT.BIN` so a later
/// type-settings change replays it instead of re-reading and re-parsing the
/// EPUB. Failure is one-way and silent: the capture disables itself, and
/// `finish` deletes the partial file — CONT.BIN is purely an accelerator, so
/// the build itself never fails on its account.
pub struct ContentCapture<
    'd,
    's,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    /// `None` once disabled (setup or write failure).
    file: Option<File<'d, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
    stage: &'s mut [u8],
    len: usize,
    source_identity: (u32, u32),
    /// The book has an image index; the stream names its images by slot.
    /// Stamped into the header when the capture finishes.
    has_images: bool,
    spine_count: u16,
    hyphenation: proto::hyphen::Hyphenation,
}

impl<'d, 's, D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    ContentCapture<'d, 's, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    /// Create `CONT.BIN` in the book's cache dir (from `open_v2_content_dir`)
    /// and write its header with `complete = false`; the flag flips in
    /// `finish` only after the whole spine walk captured. Any failure — or
    /// `None` for the dir — returns a disabled capture.
    pub fn begin(
        dir: Option<&'d Directory<'d, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
        source_identity: (u32, u32),
        stage: &'s mut [u8],
        hyphenation: proto::hyphen::Hyphenation,
    ) -> Self {
        let mut capture = Self {
            file: None,
            stage,
            len: 0,
            source_identity,
            has_images: false,
            spine_count: 0,
            hyphenation,
        };
        let Some(dir) = dir else {
            return capture;
        };
        let Ok(file) = dir.open_file_in_dir(CACHE_CONTENT_FILE, Mode::ReadWriteCreateOrTruncate)
        else {
            return capture;
        };
        let mut header = [0u8; CONTENT_HEADER_BYTES];
        let encoded = encode_content_header(
            ContentHeader {
                source_hash: source_identity.0,
                source_size: source_identity.1,
                complete: false,
                has_images: false,
                spine_count: 0,
                content_len: 0,
                hyphenation,
            },
            &mut header,
        );
        if encoded.is_ok() && file.write(&header).is_ok() {
            capture.file = Some(file);
        }
        capture
    }

    /// Re-open the `CONT.BIN` an earlier step of the same progressive build
    /// left behind, positioned to append. `spine_count` is what that step
    /// reported through [`Self::suspend`]; carrying it is what lets the final
    /// step write an accurate header.
    //
    /// The header is deliberately not touched here. It has said
    /// `complete = false` since [`Self::begin`] and stays that way until the
    /// walk actually ends, so a build abandoned between steps — by sleep, by
    /// the sync loan — leaves a file replay will refuse rather than a
    /// truncated stream it would trust.
    pub fn resume(
        dir: Option<&'d Directory<'d, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
        source_identity: (u32, u32),
        stage: &'s mut [u8],
        spine_count: u16,
        hyphenation: proto::hyphen::Hyphenation,
    ) -> Self {
        let mut capture = Self {
            file: None,
            stage,
            len: 0,
            source_identity,
            has_images: false,
            spine_count,
            hyphenation,
        };
        let Some(dir) = dir else {
            return capture;
        };
        if let Ok(file) = dir.open_file_in_dir(CACHE_CONTENT_FILE, Mode::ReadWriteAppend) {
            capture.file = Some(file);
        }
        capture
    }

    /// Flush what is staged and hand the file back to the next step of the
    /// same build, reporting whether the capture is still healthy and how many
    /// spine groups it has recorded.
    //
    /// A `false` here is not a build failure — CONT.BIN is only ever an
    /// accelerator — but it is one-way: the next step starts
    /// [`disabled`](Self::disabled) rather than appending to a file with a
    /// hole in it, and the incomplete header keeps replay away from it.
    pub fn suspend(mut self) -> (bool, u16) {
        if let Some(file) = self.file.as_ref() {
            if staged_flush(file, self.stage, &mut self.len).is_err() {
                self.file = None;
            }
        }
        let healthy = self.file.is_some();
        drop(self.file.take());
        (healthy, self.spine_count)
    }

    /// A capture that records nothing, for a continuation whose earlier step
    /// already gave up on CONT.BIN. The build carries on unaffected; only the
    /// next settings change pays a full rebuild instead of a replay.
    pub fn disabled(stage: &'s mut [u8], source_identity: (u32, u32)) -> Self {
        Self {
            file: None,
            stage,
            len: 0,
            source_identity,
            has_images: false,
            spine_count: 0,
            hyphenation: proto::hyphen::Hyphenation::None,
        }
    }

    /// Says the book has an image index, so the finished header does too.
    pub fn set_has_images(&mut self, has_images: bool) {
        self.has_images = has_images;
    }

    /// Record one image resolved against the book's image index: a block
    /// image (`kind` `Block`, its text the content image token's head and
    /// the raw `alt` after it) or an image inside its paragraph (`Inline`,
    /// its text the content inline token). The token head is staged
    /// separately from the alt, so no buffer holds the two together on
    /// this frame.
    #[expect(clippy::too_many_arguments)] // Image record fields and surrounding run state written directly to the stream.
    pub fn push_image_record(
        &mut self,
        spine_index: u16,
        kind: ContentImageKind,
        image: proto::image::token::ContentImage,
        alt: &str,
        leading_space: bool,
        drop_cap: bool,
        mode: proto::text::TextMode,
        run: (
            proto::text::TextRole,
            proto::text::FontStyle,
            proto::text::TextAlign,
        ),
        logical_offset: u32,
    ) {
        if self.file.is_none() {
            return;
        }
        let mut head = [0u8; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
        let head = proto::image::token::encode_content_inline_token(image, &mut head);
        let alt = if kind == ContentImageKind::Block {
            alt
        } else {
            ""
        };
        let Ok(text_len) = u16::try_from(head.len() + alt.len()) else {
            self.file = None;
            return;
        };
        let mut header = [0u8; CONTENT_RECORD_HEADER_BYTES];
        if encode_content_record_header(
            ContentRecordHeader {
                spine_index,
                text_len,
                role: run.0,
                style: run.1,
                align: run.2,
                paragraph_end: kind == ContentImageKind::Block,
                spine_end: false,
                logical_offset,
                image: kind,
                leading_space,
                drop_cap,
                mode,
            },
            &mut header,
        )
        .is_err()
        {
            self.file = None;
            return;
        }
        self.stage_push(&header);
        self.stage_push(head.as_bytes());
        self.stage_push(alt.as_bytes());
    }

    /// Record one `push_block` call. The text follows the fixed record
    /// header; see `proto::cache::ContentRecordHeader`.
    // One captured block, written out field by field rather than as a
    // record struct: the caller is the sink's own push_block, whose
    // arguments these already are.
    #[expect(clippy::too_many_arguments)] // Block record fields written directly to the content stream.
    pub fn push_block_record(
        &mut self,
        spine_index: u16,
        text: &str,
        role: proto::text::TextRole,
        style: proto::text::FontStyle,
        align: proto::text::TextAlign,
        paragraph_end: bool,
        mode: proto::text::TextMode,
        logical_offset: u32,
    ) {
        if self.file.is_none() {
            return;
        }
        let Ok(text_len) = u16::try_from(text.len()) else {
            self.file = None;
            return;
        };
        if text.len() > crate::READER_XHTML_SCRATCH {
            self.file = None;
            return;
        }
        let mut header = [0u8; CONTENT_RECORD_HEADER_BYTES];
        if encode_content_record_header(
            ContentRecordHeader {
                spine_index,
                text_len,
                role,
                style,
                align,
                paragraph_end,
                spine_end: false,
                logical_offset,
                image: ContentImageKind::None,
                leading_space: false,
                drop_cap: false,
                mode,
            },
            &mut header,
        )
        .is_err()
        {
            self.file = None;
            return;
        }

        self.stage_push(&header);
        self.stage_push(text.as_bytes());
    }

    /// Record the end of one spine item, so replay knows where to finish
    /// the current section run.
    pub fn spine_end(&mut self, spine_index: u16) {
        if self.file.is_none() {
            return;
        }
        self.spine_count = self.spine_count.saturating_add(1);
        let mut header = [0u8; CONTENT_RECORD_HEADER_BYTES];
        if encode_content_record_header(
            ContentRecordHeader {
                spine_index,
                text_len: 0,
                role: proto::text::TextRole::Body,
                style: proto::text::FontStyle::Regular,
                align: proto::text::TextAlign::Left,
                logical_offset: 0,
                image: ContentImageKind::None,
                leading_space: false,
                drop_cap: false,
                mode: proto::text::TextMode::Prose,
                paragraph_end: false,
                spine_end: true,
            },
            &mut header,
        )
        .is_err()
        {
            self.file = None;
            return;
        }
        self.stage_push(&header);
    }

    /// Batch small record writes through the caller-owned staging buffer
    /// via the shared `staged_write`; any write failure disables the
    /// capture.
    fn stage_push(&mut self, bytes: &[u8]) {
        let Some(file) = self.file.as_ref() else {
            return;
        };
        if staged_write(file, self.stage, &mut self.len, bytes).is_err() {
            self.file = None;
        }
    }

    /// Flush and mark the capture complete (`keep = true`, the whole spine
    /// walk captured cleanly), or delete the partial file through the same
    /// directory handle the capture was opened from. Returns whether a
    /// complete CONT.BIN was kept.
    pub fn finish(
        mut self,
        dir: Option<&Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
        keep: bool,
    ) -> bool {
        let mut kept = false;
        if keep {
            if let Some(file) = self.file.as_ref() {
                if staged_flush(file, self.stage, &mut self.len).is_err() {
                    self.file = None;
                }
            }
            if let Some(file) = self.file.as_ref() {
                let file_len = file.length();
                let mut header = [0u8; CONTENT_HEADER_BYTES];
                kept = encode_content_header(
                    ContentHeader {
                        source_hash: self.source_identity.0,
                        source_size: self.source_identity.1,
                        complete: true,
                        has_images: self.has_images,
                        spine_count: self.spine_count,
                        content_len: file_len,
                        hyphenation: self.hyphenation,
                    },
                    &mut header,
                )
                .is_ok()
                    && file.seek_from_start(0).is_ok()
                    && file.write(&header).is_ok();
            }
        }
        drop(self.file.take());
        if !kept {
            if let Some(dir) = dir {
                let _ = upload_store::remove_file_reclaiming_clusters(dir, CACHE_CONTENT_FILE);
            }
        }
        kept
    }
}

/// Load only the labels (title/author), the resident TOC copy and whether
/// the book has images from a book's v2 index, accepting any layout config
/// or custom-font identity: the content replay path runs precisely when the
/// index is layout-invalid, but these are settings-independent and must
/// survive into the rewritten index. Deliberately does not touch the
/// section index.
pub fn load_v2_book_labels_and_toc<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    library: &mut ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_book_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; BOOK_V2_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return false;
        }
        let Ok(header) = decode_book_v2_header(&header_bytes) else {
            return false;
        };
        if header.source_hash != source_identity.0
            || header.source_size != source_identity.1
            || header.section_count as usize > MAX_BOOK_SECTIONS
            || !v2_toc_label_bounds_ok(&header)
        {
            return false;
        }
        let toc_offset =
            BOOK_V2_HEADER_BYTES + header.section_count as usize * BOOK_V2_SECTION_RECORD_BYTES;
        if file.seek_from_start(toc_offset as u32).is_err() {
            return false;
        }
        if !read_v2_toc_into_library(file, &header, library)
            || !read_v2_labels_into_library(file, &header, library)
        {
            return false;
        }
        // The book's, not the layout's, like the labels: an index rebuilt
        // from this one says the book has images as this one did.
        library.set_book_has_images(header.has_images);
        true
    })
    .unwrap_or(false)
}

fn with_v2_section_file<
    R,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    layout_key: u8,
    spine: u16,
    mode: Mode,
    f: impl for<'a> FnOnce(&File<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>) -> R,
) -> Option<R>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let book_dir = open_v2_book_dir(root, owner)?;
    let sections = book_dir.open_dir(CACHE_SECTIONS_DIR).ok()?;
    let mut name = String::<CACHE_SECTION_FILE_BYTES>::new();
    section_file_name(layout_key, spine, &mut name);
    let file = sections.open_file_in_dir(name.as_str(), mode).ok()?;
    Some(f(&file))
}

/// Reads one page anchor of a section file, validating it against expected
/// metadata. Page 0 has to start where the index says the section does.
///
/// The file's length is checked before each read, so a read that fails is the
/// card refusing rather than a file too short to hold the page.
fn read_section_page_anchor<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    library: &ReaderStore,
    source_identity: (u32, u32),
    expected: &BookV2SectionRecord,
    page: u16,
) -> CachedAnchor
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let want_config = layout::reader_layout_config(library.type_settings(), library.portrait());
    let want_font = library.custom_font_identity();
    let book_dir = match open_v2_book_dir_checked(root, owner) {
        Ok(Some(dir)) => dir,
        Ok(None) => return CachedAnchor::Absent,
        Err(()) => return CachedAnchor::Fault,
    };
    // A file where the directory belongs, or a directory where the section
    // file belongs, comes from an entry the card read back: no section file
    // can be at that path, as surely as when nothing is. The claim above gets
    // no such reading, since an unreadable claim leaves the owner unknown.
    let sections = match book_dir.open_dir(CACHE_SECTIONS_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound | embedded_sdmmc::Error::OpenedFileAsDir) => {
            return CachedAnchor::Absent
        }
        Err(_) => return CachedAnchor::Fault,
    };
    let mut name = String::<CACHE_SECTION_FILE_BYTES>::new();
    section_file_name(library.layout_key(), expected.section, &mut name);
    let file = match sections.open_file_in_dir(name.as_str(), Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound | embedded_sdmmc::Error::OpenedDirAsFile) => {
            return CachedAnchor::Absent
        }
        Err(_) => return CachedAnchor::Fault,
    };
    let length = file.length() as usize;
    if length < SECTION_V2_HEADER_BYTES {
        return CachedAnchor::Absent;
    }
    let mut header_bytes = [0u8; SECTION_V2_HEADER_BYTES];
    if read_exact_file(&file, &mut header_bytes).is_err() {
        return CachedAnchor::Fault;
    }
    let Ok(header) = decode_section_v2_header(&header_bytes) else {
        return CachedAnchor::Absent;
    };
    if header.spine != expected.spine
        || header.page_count != expected.page_count
        || header.source_hash != source_identity.0
        || header.source_size != source_identity.1
        || header.font_config != want_config
        || header.custom_font_identity != want_font
        || page >= header.page_count
    {
        return CachedAnchor::Absent;
    }
    let at = SECTION_V2_HEADER_BYTES
        + header.page_count as usize * PAGE_RECORD_BYTES
        + page as usize * PAGE_ANCHOR_BYTES;
    if at + PAGE_ANCHOR_BYTES > length {
        return CachedAnchor::Absent;
    }
    let mut anchor_bytes = [0u8; PAGE_ANCHOR_BYTES];
    if file.seek_from_start(at as u32).is_err()
        || read_exact_file(&file, &mut anchor_bytes).is_err()
    {
        return CachedAnchor::Fault;
    }
    let offset = u32::from_le_bytes(anchor_bytes);
    // No anchor falls below where the index starts the section.
    let fits = if page == 0 {
        offset == expected.logical_offset
    } else {
        offset >= expected.logical_offset
    };
    if !fits {
        return CachedAnchor::Absent;
    }
    CachedAnchor::Found(ContentAnchor::at(header.spine, offset))
}

/// Which page of one section holds `anchor`, as an index within that section.
///
/// Reads the section's page anchors and verifies offsets against the index.
/// Returns `None` if the section cannot be read, does not match the index, or
/// does not contain the anchor.
pub fn page_of_anchor_in_section<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    library: &ReaderStore,
    source_identity: (u32, u32),
    section: u16,
    anchor: proto::anchor::ContentAnchor,
) -> Option<u16>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let want_config = layout::reader_layout_config(library.type_settings(), library.portrait());
    let want_font = library.custom_font_identity();
    let page = with_v2_section_file(
        root,
        owner,
        library.layout_key(),
        section,
        Mode::ReadOnly,
        |file| {
            let mut header = [0u8; SECTION_V2_HEADER_BYTES];
            if read_exact_file(file, &mut header).is_err() {
                return None;
            }
            let header = decode_section_v2_header(&header).ok()?;
            // Validate all layout, font, and source attributes matching the section.
            if header.spine != anchor.spine
                || header.source_hash != source_identity.0
                || header.source_size != source_identity.1
                || header.font_config != want_config
                || header.custom_font_identity != want_font
            {
                return None;
            }
            let page_count = header.page_count as usize;
            if page_count == 0 {
                return None;
            }
            let section_record = library.book_section(section as usize);
            if let Some(record) = section_record {
                if record.section != section
                    || record.spine != header.spine
                    || record.page_count != header.page_count
                {
                    return None;
                }
            }
            let skip = (page_count * PAGE_RECORD_BYTES) as u32;
            file.seek_from_current(skip as i32).ok()?;
            let mut found = None;
            let mut prev_offset: Option<u32> = None;
            if !read_records_batched(file, PAGE_ANCHOR_BYTES, page_count, |index, bytes| {
                let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                if index == 0 {
                    if let Some(record) = section_record {
                        if record.logical_offset != offset {
                            return false;
                        }
                    }
                }
                if let Some(prev) = prev_offset {
                    if offset < prev {
                        return false;
                    }
                }
                prev_offset = Some(offset);
                if ContentAnchor::at(header.spine, offset) <= anchor {
                    found = Some(index as u16);
                }
                true
            }) {
                return None;
            }
            found.or(if section == 0 && anchor.spine == header.spine {
                Some(0)
            } else {
                None
            })
        },
    )
    .flatten()?;

    if let Some((next_sec, next_rec)) = section
        .checked_add(1)
        .and_then(|s| library.book_section(s as usize).map(|r| (s, r)))
    {
        if next_rec.section != next_sec {
            return None;
        }
        let next_start =
            read_section_page_anchor(root, owner, library, source_identity, &next_rec, 0)
                .found()?;
        if anchor >= next_start {
            return None;
        }
    }

    Some(page)
}

fn with_v2_book_file<
    R,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    mode: Mode,
    f: impl for<'a> FnOnce(&File<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>) -> R,
) -> Option<R>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let book_dir = if matches!(mode, Mode::ReadOnly) {
        open_v2_book_dir(root, owner)?
    } else {
        open_v2_book_dir_for_writer(root, owner)?
    };
    let file = book_dir.open_file_in_dir(CACHE_BOOK_FILE, mode).ok()?;
    Some(f(&file))
}

fn with_v2_toc_file<
    R,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    mode: Mode,
    f: impl for<'a> FnOnce(&File<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>) -> R,
) -> Option<R>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let book_dir = if matches!(mode, Mode::ReadOnly) {
        open_v2_book_dir(root, owner)?
    } else {
        open_v2_book_dir_for_writer(root, owner)?
    };
    let file = book_dir.open_file_in_dir(CACHE_TOC_FILE, mode).ok()?;
    Some(f(&file))
}

/// Commit a contiguous TOC window only after the entire read succeeds.
/// `read` is injected by tests to exercise a partial SD transfer.
fn read_toc_window_into_text(
    library: &mut ReaderStore,
    start: usize,
    len: usize,
    total: usize,
    read: impl FnOnce(&mut [u8]) -> bool,
) -> bool {
    library.invalidate_toc_window();
    let Some(buf) = library.cached_text_mut(len * TOC_CHAPTER_RECORD_BYTES) else {
        return false;
    };
    if !read(buf) {
        return false;
    }
    library.set_toc_window(start, len, total);
    true
}

/// Sparse records use the same retire-before-write rule. A later failed seek
/// or read must not leave the first overwritten slot mapped to an old chapter.
fn read_sparse_toc_into_text(
    library: &mut ReaderStore,
    indices: &[u16],
    total: usize,
    mut read: impl FnMut(u16, &mut [u8]) -> bool,
) -> bool {
    if indices.is_empty() || indices.len() > crate::store::TOC_SPARSE_CAPACITY {
        return false;
    }
    library.invalidate_toc_window();
    let Some(buf) = library.cached_text_mut(indices.len() * TOC_CHAPTER_RECORD_BYTES) else {
        return false;
    };
    let mut previous = None;
    for (slot, &chapter) in indices.iter().enumerate() {
        if chapter as usize >= total || previous.is_some_and(|p| chapter <= p) {
            return false;
        }
        previous = Some(chapter);
        let start = slot * TOC_CHAPTER_RECORD_BYTES;
        if !read(chapter, &mut buf[start..start + TOC_CHAPTER_RECORD_BYTES]) {
            return false;
        }
    }
    library.set_toc_sparse_window(indices, total);
    true
}

/// Load the on-disk chapter list (TOC.BIN) into the store's text buffer for
/// the Chapters overview. Reuses the section text buffer -- the reading
/// section is reloaded on exit -- so no resident RAM is spent on the list.
pub fn load_v2_toc_into_text<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    library: &mut ReaderStore,
    window_start: usize,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_toc_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; TOC_FILE_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            cache_log!("toc window: header read failed");
            return false;
        }
        let Ok(header) = decode_toc_file_header(&header_bytes) else {
            cache_log!("toc window: header decode failed");
            return false;
        };
        if header.source_hash != source_identity.0 || header.source_size != source_identity.1 {
            cache_log!("toc window: identity mismatch");
            return false;
        }
        let total = header.chapter_count as usize;
        let start = window_start.min(total.saturating_sub(1));
        let len = (total - start).min(crate::store::TOC_WINDOW_CAPACITY);
        let offset = TOC_FILE_HEADER_BYTES + start * TOC_CHAPTER_RECORD_BYTES;
        if file.seek_from_start(offset as u32).is_err() {
            cache_log!("toc window: seek failed");
            return false;
        }
        read_toc_window_into_text(library, start, len, total, |buf| {
            if read_exact_file(file, buf).is_err() {
                cache_log!("toc window: body read failed");
                false
            } else {
                true
            }
        })
    })
    .unwrap_or(false)
}

/// Load just the visible TOC rows for a collapsed viewport whose physical
/// chapter indices span more than the 256-record contiguous text arena.
/// Records remain in on-disk order, with their absolute indices held in the
/// store's small sparse map; the text arena is reused, not enlarged.
pub fn load_v2_toc_sparse_into_text<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    library: &mut ReaderStore,
    indices: &[u16],
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if indices.is_empty() || indices.len() > crate::store::TOC_SPARSE_CAPACITY {
        return false;
    }
    with_v2_toc_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; TOC_FILE_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return false;
        }
        let Ok(header) = decode_toc_file_header(&header_bytes) else {
            return false;
        };
        if header.source_hash != source_identity.0 || header.source_size != source_identity.1 {
            return false;
        }
        let total = header.chapter_count as usize;
        read_sparse_toc_into_text(library, indices, total, |chapter, buf| {
            let offset = TOC_FILE_HEADER_BYTES + chapter as usize * TOC_CHAPTER_RECORD_BYTES;
            file.seek_from_start(offset as u32).is_ok() && read_exact_file(file, buf).is_ok()
        })
    })
    .unwrap_or(false)
}

/// Fill the resident per-section `chapter_start` marks from TOC.BIN, so the
/// firmware can resolve the current chapter for any reading page across the
/// whole book -- past the 128-entry resident/event caps and past chapter 255
/// (the map is bounded by the section count, not the chapter count). The
/// book index must already be loaded so spines resolve to sections.
pub fn load_v2_toc_chapter_map<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    library: &mut ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_toc_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; TOC_FILE_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return false;
        }
        let Ok(header) = decode_toc_file_header(&header_bytes) else {
            return false;
        };
        if header.source_hash != source_identity.0 || header.source_size != source_identity.1 {
            return false;
        }
        let section_count = library.book_section_count().min(MAX_BOOK_SECTIONS);
        library.chapter_start.fill(0);
        library.chapter_subsections.fill(0);
        library.chapter_start_ready = false;
        library.chapter_start_section_count = 0;
        let mut stack = [0u8; 8];
        let mut depth = 0usize;
        if !read_records_batched(
            file,
            TOC_CHAPTER_RECORD_BYTES,
            header.chapter_count as usize,
            |index, bytes| {
                let spine = i16::from_le_bytes([bytes[0], bytes[1]]);
                let raw_level = bytes[2];
                while depth > 0 && stack[depth - 1] >= raw_level {
                    depth -= 1;
                }
                let is_sub = if depth == 0 {
                    stack[0] = raw_level;
                    depth = 1;
                    false
                } else {
                    if depth < stack.len() {
                        stack[depth] = raw_level;
                        depth += 1;
                    }
                    true
                };
                if is_sub && index < app_core::MAX_SD_CHAPTER_SUBSECTIONS {
                    library.chapter_subsections[index / 8] |= 1 << (index % 8);
                }
                proto::cache::mark_chapter_start_iter(
                    &mut library.chapter_start[..section_count],
                    library.book_sections.iter(),
                    index as u16,
                    spine,
                );
                true
            },
        ) {
            // An interrupted chapter-map read may already have set some
            // subsection bits. Neither the event nor the Contents screen
            // checks chapter_start_ready before using those bits.
            library.chapter_subsections.fill(0);
            return false;
        }
        library.chapter_start_ready = true;
        library.chapter_start_section_count = section_count;
        true
    })
    .unwrap_or(false)
}

/// Read one chapter's title straight from its TOC.BIN record (a single seek
/// and 48-byte read) into the resident current-chapter slot, so the Home and
/// sleep colophons can name a chapter the 128-entry resident list omits.
pub fn read_v2_toc_chapter_title<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    chapter: u16,
    library: &mut ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_v2_toc_file(root, owner, Mode::ReadOnly, |file| {
        let mut header_bytes = [0u8; TOC_FILE_HEADER_BYTES];
        if read_exact_file(file, &mut header_bytes).is_err() {
            return false;
        }
        let Ok(header) = decode_toc_file_header(&header_bytes) else {
            return false;
        };
        if header.source_hash != source_identity.0
            || header.source_size != source_identity.1
            || chapter >= header.chapter_count
        {
            return false;
        }
        let offset = (TOC_FILE_HEADER_BYTES + chapter as usize * TOC_CHAPTER_RECORD_BYTES) as u32;
        if file.seek_from_start(offset).is_err() {
            return false;
        }
        let mut record = [0u8; TOC_CHAPTER_RECORD_BYTES];
        if read_exact_file(file, &mut record).is_err() {
            return false;
        }
        let Ok(parsed) = decode_toc_chapter(&record) else {
            return false;
        };
        library.set_current_chapter(chapter, parsed.title_str(), source_identity);
        true
    })
    .unwrap_or(false)
}

/// Write the full chapter list to TOC.BIN: a header plus `chapter_count`
/// pre-encoded `TOC_CHAPTER_RECORD_BYTES` records (the caller assembles them
/// in a scratch buffer during the TOC parse). Keeping the list on the card
/// lets a long book's TOC stay out of the tight reader RAM.
pub fn write_v2_toc_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    chapter_count: usize,
    records: &[u8],
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if ensure_v2_cache_dirs(root, owner).is_err() {
        return false;
    }
    with_v2_toc_file(root, owner, Mode::ReadWriteCreateOrTruncate, |file| {
        let header = TocFileHeader {
            source_hash: source_identity.0,
            source_size: source_identity.1,
            chapter_count: chapter_count.min(u16::MAX as usize) as u16,
        };
        let mut header_bytes = [0u8; TOC_FILE_HEADER_BYTES];
        if encode_toc_file_header(header, &mut header_bytes).is_err()
            || file.write(&header_bytes).is_err()
        {
            return false;
        }
        !records.is_empty() && file.write(records).is_ok() || records.is_empty()
    })
    .unwrap_or(false)
}

fn load_v2_section_body<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    header: SectionV2Header,
    library: &mut ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let page_count = header.page_count as usize;
    let block_count = header.block_count as usize;
    let text_bytes = header.text_bytes as usize;
    if !library.can_hold_section(page_count, block_count, text_bytes) {
        return false;
    }
    library.clear_lines();
    if !read_records_batched(file, PAGE_RECORD_BYTES, page_count, |index, bytes| {
        let Ok(page) = decode_page(bytes) else {
            return false;
        };
        library.set_cached_page(index, page, header.spine)
    }) {
        return false;
    }
    let mut prev_page_offset: Option<u32> = None;
    if !read_records_batched(file, PAGE_ANCHOR_BYTES, page_count, |index, bytes| {
        let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if let Some(prev) = prev_page_offset {
            if offset < prev {
                return false;
            }
        }
        prev_page_offset = Some(offset);
        library.set_cached_page_offset(index, offset)
    }) {
        return false;
    }
    if !read_records_batched(file, BLOCK_RECORD_BYTES, block_count, |index, bytes| {
        let Ok(block) = decode_block(bytes) else {
            return false;
        };
        library.set_cached_block(
            index,
            block,
            display_style_for_proto_style(block.style),
            header.spine,
        )
    }) {
        return false;
    }
    if !read_records_batched(file, BLOCK_ANCHOR_BYTES, block_count, |index, bytes| {
        library.set_cached_block_offset(
            index,
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        )
    }) {
        return false;
    }
    if !read_records_batched(file, 1, block_count, |index, bytes| {
        library.set_cached_paragraph_end(index, bytes[0] & 0b01 != 0)
            && library.set_cached_paragraph_start(index, bytes[0] & 0b10 != 0)
    }) {
        return false;
    }
    let Some(text) = library.cached_text_mut(text_bytes) else {
        return false;
    };
    if read_exact_file(file, text).is_err() {
        return false;
    }
    library.finish_cached_section(
        header.spine,
        page_count,
        block_count,
        text_bytes,
        header.partial,
        header.ends_spine,
    );
    true
}

fn write_v2_section_body<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source_identity: (u32, u32),
    spine: u16,
    library: &ReaderStore,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let header = SectionV2Header {
        source_hash: source_identity.0,
        source_size: source_identity.1,
        spine,
        page_count: library.page_count.min(u16::MAX as usize) as u16,
        block_count: library.block_count.min(u16::MAX as usize) as u16,
        text_bytes: library.text_len.min(u32::MAX as usize) as u32,
        viewport_width: 800,
        viewport_height: 480,
        font_config: layout::reader_layout_config(library.type_settings(), library.portrait()),
        custom_font_identity: library.custom_font_identity(),
        bytes_consumed: 0,
        total_bytes: 0,
        partial: library.section_partial,
        degraded: library.kerning_degraded,
        ends_spine: library.section_ends_spine,
    };
    let mut bytes = [0u8; SECTION_V2_HEADER_BYTES];
    if encode_section_v2_header(header, &mut bytes).is_err() {
        cache_log!("cache: v2 encode header failed");
        return false;
    }
    write_section_records(file, library, &bytes)
}

fn write_section_records<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &ReaderStore,
    header: &[u8; SECTION_V2_HEADER_BYTES],
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut record = [0u8; 16];
    let mut stage = WriteStage::new(file);
    if stage.push(header).is_err() {
        cache_log!("cache: v2 write header failed");
        return false;
    }
    for page in library.pages.iter().take(library.page_count) {
        if encode_page(*page, &mut record[..PAGE_RECORD_BYTES]).is_err()
            || stage.push(&record[..PAGE_RECORD_BYTES]).is_err()
        {
            cache_log!("cache: write page record failed");
            return false;
        }
    }
    for offset in library.page_offset.iter().take(library.page_count) {
        if stage.push(&offset.to_le_bytes()).is_err() {
            cache_log!("cache: write page anchor failed");
            return false;
        }
    }
    for block in library.blocks.iter().take(library.block_count) {
        if encode_block(*block, &mut record[..BLOCK_RECORD_BYTES]).is_err()
            || stage.push(&record[..BLOCK_RECORD_BYTES]).is_err()
        {
            cache_log!("cache: write block record failed");
            return false;
        }
    }
    for offset in library.block_offset.iter().take(library.block_count) {
        if stage.push(&offset.to_le_bytes()).is_err() {
            cache_log!("cache: write block anchor failed");
            return false;
        }
    }
    // One flag byte per block: bit 0 marks a paragraph end, bit 1 a
    // paragraph start (the indented opening line).
    for index in 0..library.block_count {
        let end = library.block_paragraph_end[index];
        let start = library.block_paragraph_start[index];
        let flag = (end as u8) | ((start as u8) << 1);
        if stage.push(&[flag]).is_err() {
            cache_log!("cache: write paragraph flag failed");
            return false;
        }
    }
    if stage.push(&library.text[..library.text_len]).is_err() || stage.flush().is_err() {
        cache_log!("cache: write staged section failed");
        return false;
    }
    true
}

/// Staging size for batched record reads. Kept small: this sits on the
/// stack inside the EPUB open path, in the same tight budget region.
const RECORD_STAGE_BYTES: usize = 256;

/// FAT sectors are 512 bytes. Keep the read stage small, but give the write
/// stage one sector so each interior sector can be written without a read.
const WRITE_BLOCK_BYTES: usize = 512;

/// Append through a caller-owned stage, respecting the physical file offset.
/// Both WriteStage and ContentCapture (including a resumed capture) use this
/// path. Only a leading or trailing partial sector needs read-modify-write.
fn staged_write<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    buf: &mut [u8],
    len: &mut usize,
    bytes: &[u8],
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    stage_aligned(file.offset() as usize, buf, len, bytes, |chunk| {
        file.write(chunk).map_err(|_| ())
    })
}

/// Fill the current sector before advancing; pass aligned bulk text directly
/// to the filesystem. `offset` is the committed file position, not the
/// position including buffered bytes.
fn stage_aligned(
    offset: usize,
    buf: &mut [u8],
    len: &mut usize,
    mut bytes: &[u8],
    mut write: impl FnMut(&[u8]) -> Result<(), ()>,
) -> Result<(), ()> {
    let mut within = offset % WRITE_BLOCK_BYTES;
    while !bytes.is_empty() {
        if *len == 0 && within == 0 && bytes.len() >= WRITE_BLOCK_BYTES {
            let whole = bytes.len() / WRITE_BLOCK_BYTES * WRITE_BLOCK_BYTES;
            write(&bytes[..whole])?;
            bytes = &bytes[whole..];
            continue;
        }

        let limit = (WRITE_BLOCK_BYTES - within).min(buf.len());
        if limit == 0 {
            return Err(());
        }
        let take = (limit - *len).min(bytes.len());
        buf[*len..*len + take].copy_from_slice(&bytes[..take]);
        *len += take;
        bytes = &bytes[take..];
        if *len == limit {
            *len = 0;
            write(&buf[..limit])?;
            within = (within + limit) % WRITE_BLOCK_BYTES;
        }
    }
    Ok(())
}

/// Write out whatever `staged_write` has accumulated. `len` resets even on
/// failure so a disabled writer can't replay stale bytes.
fn staged_flush<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    buf: &[u8],
    len: &mut usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if *len == 0 {
        return Ok(());
    }
    let result = file.write(&buf[..*len]).map_err(|_| ());
    *len = 0;
    result
}

/// Batch small writes through one staging buffer — the write-side twin of
/// `read_records_batched`. The FAT layer pays the same per-call overhead on
/// writes (block lookup plus a read-modify-write of the current sector), so
/// 1-16 byte record writes dominate section write time without it.
struct WriteStage<
    'f,
    'v,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    file: &'f File<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    buf: [u8; WRITE_BLOCK_BYTES],
    len: usize,
}

impl<'f, 'v, D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    WriteStage<'f, 'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn new(file: &'f File<'v, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>) -> Self {
        Self {
            file,
            buf: [0u8; WRITE_BLOCK_BYTES],
            len: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), ()> {
        staged_write(self.file, &mut self.buf, &mut self.len, bytes)
    }

    fn flush(&mut self) -> Result<(), ()> {
        staged_flush(self.file, &self.buf, &mut self.len)
    }
}

/// Read `count` fixed-size records through one staging buffer instead of
/// one embedded-sdmmc read call per record; the FAT layer pays per-call
/// overhead, so 4-16 byte reads dominate section and index load time.
fn read_records_batched<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    record_len: usize,
    count: usize,
    mut apply: impl FnMut(usize, &[u8]) -> bool,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if record_len == 0 || record_len > RECORD_STAGE_BYTES {
        return false;
    }
    let mut stage = [0u8; RECORD_STAGE_BYTES];
    let per_batch = (RECORD_STAGE_BYTES / record_len) * record_len;
    let mut index = 0usize;
    while index < count {
        let take = ((count - index) * record_len).min(per_batch);
        if read_exact_file(file, &mut stage[..take]).is_err() {
            return false;
        }
        for chunk in stage[..take].chunks_exact(record_len) {
            if !apply(index, chunk) {
                return false;
            }
            index += 1;
        }
    }
    true
}

#[allow(clippy::result_unit_err)] // Nothing to report but failure: the card gives no distinguishable reason and every caller only branches on success.
pub fn read_exact_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    mut out: &mut [u8],
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    while !out.is_empty() {
        let read = file.read(out).map_err(|_| ())?;
        if read == 0 {
            return Err(());
        }
        let tmp = out;
        out = &mut tmp[read..];
    }
    Ok(())
}

fn display_style_for_proto_style(style: proto::text::FontStyle) -> FontStyle {
    match style {
        proto::text::FontStyle::BoldItalic => FontStyle::BoldItalic,
        proto::text::FontStyle::Bold => FontStyle::Bold,
        proto::text::FontStyle::Italic => FontStyle::Italic,
        proto::text::FontStyle::Regular => FontStyle::Regular,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    fn batch_of(after: Option<&str>, names: &[&str]) -> std::vec::Vec<std::string::String> {
        let mut batch = FontPackBatch::after(after.and_then(FontPackFile::new));
        for name in names {
            batch.offer(name);
        }
        batch
            .files()
            .iter()
            .map(|file| std::string::String::from(file.as_str()))
            .collect()
    }

    /// A walk keeps the pack files of the folder in name order, whatever
    /// order the folder gives them in, and nothing that is not named as one.
    #[test]
    fn a_font_folder_walk_keeps_pack_files_in_name_order() {
        assert_eq!(
            batch_of(
                None,
                &[
                    "ZEBRA.FNT",
                    "NOTES.TXT",
                    "ALPHA.FNT",
                    "FNT",
                    ".FNT",
                    "CUSTOM.FNT",
                    "ALPHA.FNT",
                    "LOWER.fnt",
                    "MUCHTOOLONG.FNT",
                ]
            ),
            ["ALPHA.FNT", "CUSTOM.FNT", "ZEBRA.FNT"]
        );
    }

    /// A full walk holds the lowest names, and the next walk takes up after
    /// its last, so a folder of any size is covered eight names at a time.
    #[test]
    fn a_font_folder_walk_takes_eight_names_and_the_next_goes_on() {
        let names: std::vec::Vec<std::string::String> = (0..20)
            .rev()
            .map(|at| std::format!("P{at:02}.FNT"))
            .collect();
        let names: std::vec::Vec<&str> = names.iter().map(|name| name.as_str()).collect();
        let first = batch_of(None, &names);
        assert_eq!(first.len(), MAX_FONT_PACKS);
        assert_eq!(first[0], "P00.FNT");
        assert_eq!(first[7], "P07.FNT");
        let second = batch_of(Some("P07.FNT"), &names);
        assert_eq!(second[0], "P08.FNT");
        assert_eq!(second[7], "P15.FNT");
        let last = batch_of(Some("P15.FNT"), &names);
        assert_eq!(last, ["P16.FNT", "P17.FNT", "P18.FNT", "P19.FNT"]);
    }

    #[test]
    fn staged_writes_fill_sectors_across_records_and_bulk_text() {
        for offset in [0, 24, 56, 511, 513] {
            let input: std::vec::Vec<u8> = (0..4097).map(|i| (i % 251) as u8).collect();
            let mut buf = [0; WRITE_BLOCK_BYTES];
            let mut len = 0;
            let mut output = std::vec::Vec::new();
            let mut writes = std::vec::Vec::new();

            // Small records followed by bulk text, as in a section file.
            let mut chunks: std::vec::Vec<&[u8]> = input[..1031].chunks(17).collect();
            chunks.push(&input[1031..]);
            for chunk in chunks {
                stage_aligned(offset + output.len(), &mut buf, &mut len, chunk, |bytes| {
                    writes.push((offset + output.len(), bytes.len()));
                    output.extend_from_slice(bytes);
                    Ok(())
                })
                .unwrap();
            }
            if len != 0 {
                writes.push((offset + output.len(), len));
                output.extend_from_slice(&buf[..len]);
            }
            assert_eq!(output, input);
            for (i, &(start, count)) in writes.iter().enumerate() {
                if i != 0 {
                    assert_eq!(start % WRITE_BLOCK_BYTES, 0);
                }
                if i + 1 != writes.len() {
                    assert_eq!((start + count) % WRITE_BLOCK_BYTES, 0);
                }
            }
            let blocks: usize = writes
                .iter()
                .map(|&(start, count)| {
                    (start % WRITE_BLOCK_BYTES + count).div_ceil(WRITE_BLOCK_BYTES)
                })
                .sum();
            assert_eq!(
                blocks,
                (offset % WRITE_BLOCK_BYTES + input.len()).div_ceil(WRITE_BLOCK_BYTES)
            );
        }
    }

    #[test]
    fn staged_write_failure_discards_the_failed_buffer() {
        let mut buf = [0; WRITE_BLOCK_BYTES];
        let mut len = 0;
        stage_aligned(24, &mut buf, &mut len, &[1; 100], |_| {
            panic!("a partial sector must stay buffered")
        })
        .unwrap();
        assert_eq!(len, 100);
        assert!(stage_aligned(24, &mut buf, &mut len, &[2; 388], |_| Err(())).is_err());
        assert_eq!(len, 0);
    }

    #[test]
    fn sparse_toc_second_read_fault_retires_old_chapter_mappings() {
        let mut library = std::boxed::Box::new(ReaderStore::new());
        library.set_toc_sparse_window(&[0, 261], 320);
        assert!(library.toc_record_loaded(0));
        assert!(library.toc_record_loaded(261));

        let mut reads = 0;
        assert!(!read_sparse_toc_into_text(
            &mut library,
            &[10, 300],
            320,
            |_chapter, buf| {
                reads += 1;
                if reads == 1 {
                    buf.fill(0x5a);
                    true
                } else {
                    // A card that returned part of the second record before
                    // refusing must not leave the old index live.
                    buf[..8].fill(0x55);
                    false
                }
            },
        ));
        assert_eq!(reads, 2);
        for chapter in [0, 261, 10, 300] {
            assert!(
                !library.toc_record_loaded(chapter),
                "partially overwritten chapter {chapter} must not be addressable"
            );
        }
        assert!(library.text_holds_toc(), "keep TOC mode for retry");
        assert_eq!(library.overview_chapter_count(), 320);
        assert!(library.toc_sparse_indices().is_empty());

        // Once a complete retry lands, publish only its new mapping.
        assert!(read_sparse_toc_into_text(
            &mut library,
            &[10, 300],
            320,
            |_chapter, buf| {
                buf.fill(0);
                true
            },
        ));
        assert!(library.toc_record_loaded(10));
        assert!(library.toc_record_loaded(300));
        assert!(!library.toc_record_loaded(0));
    }

    #[test]
    fn contiguous_toc_short_read_retires_old_mapping() {
        let mut library = std::boxed::Box::new(ReaderStore::new());
        library.set_toc_window(120, 30, 320);
        assert!(library.toc_record_loaded(120));
        assert!(library.toc_record_loaded(149));

        assert!(!read_toc_window_into_text(
            &mut library,
            0,
            50,
            320,
            |buf| {
                buf[..TOC_CHAPTER_RECORD_BYTES].fill(0x77);
                false
            },
        ));
        for chapter in [0, 49, 120, 149] {
            assert!(!library.toc_record_loaded(chapter));
        }
        assert!(library.text_holds_toc());
        assert_eq!(library.overview_chapter_count(), 320);
    }

    #[test]
    fn section_ordinal_parsing_bounds_and_overflow() {
        assert_eq!(section_ordinal_from_name("S00000.BIN", 0), Some(0));
        assert_eq!(section_ordinal_from_name("S00999.BIN", 0), Some(999));
        assert_eq!(section_ordinal_from_name("S001024.BIN", 0), Some(1024));
        assert_eq!(section_ordinal_from_name("S0065535.BIN", 0), Some(65535));
        assert_eq!(section_ordinal_from_name("S0065536.BIN", 0), None);
        assert_eq!(section_ordinal_from_name("S0099999.BIN", 0), None);
    }
}
