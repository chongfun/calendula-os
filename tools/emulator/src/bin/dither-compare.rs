//! Renders pictures through every dither pipeline, for a choice made by
//! eye, and times each pipeline's rows on the host.
//!
//! A picture is sized to the page box from its dimensions alone
//! (`fits_inline` selects the inline size, otherwise the block size), without
//! parsing EPUB XHTML paragraph context. A small picture standing alone in an
//! EPUB paragraph is therefore shown at its inline size here rather than the
//! block size the device uses. Pictures are decoded by the firmware's decoders
//! in the scratch the device lends them, and dithered by `proto::image::dither`
//! eight ways. A panel holds the bits a build with that pipeline would store.
//! It does not show the look on the glass, where ink dots spread.
//!
//! Build with `--features device-x3` for the X3's page boxes. See
//! `tools/dither-compare.sh`.

use display::fb::Framebuffer;
use display::font::{draw_text, literata_small, measure_text, FontStyle};
use proto::epub::{DecompressorOxide, ZipArchive, ZipEntry, ZipError, ZipInflateScratch};
use proto::image::dither::{DitherPipeline, Ditherer, PipelineDitherer};
use proto::image::index::is_image_path;
use proto::image::jpeg::{self, JpegDecodeQuality, JpegError};
use proto::image::png::{self, PngDecoder};
use proto::image::SinkError;
use std::error::Error;
use std::fs;
use std::hint::black_box;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use ui::reading::{fit_image, fit_inline_image, fits_inline, PageBox};

/// The scratch a decode gets on the device, so a picture that runs out of
/// room there runs out here: the XHTML window for the error rows, a packed
/// row and the decoder (`reader_cache::READER_XHTML_SCRATCH`), and the input
/// buffer, half of `READER_COMPRESSED_SCRATCH`.
const DEVICE_WINDOW_BYTES: usize = 24_576;
const DEVICE_INPUT_BYTES: usize = 4_096;
/// Matches `storage::image_decode::DEFLATED_MAX_BYTES`: the device refuses
/// deflated EPUB images larger than 4 MiB before spooling them to the card.
const DEVICE_DEFLATED_MAX_BYTES: u32 = 4 * 1024 * 1024;

/// The pictures the repository holds: four small test markers. None is a
/// photo or an engraving.
const FIXTURES: [(&str, &[u8]); 4] = [
    (
        "fixture-orientation-test",
        include_bytes!("../../../../fixtures/images/orientation-test.png"),
    ),
    (
        "fixture-orientation-small",
        include_bytes!("../../../../fixtures/images/orientation-small.png"),
    ),
    (
        "fixture-inline-initial",
        include_bytes!("../../../../fixtures/images/inline-initial.png"),
    ),
    (
        "fixture-inline-symbol",
        include_bytes!("../../../../fixtures/images/inline-symbol.png"),
    ),
];

/// The sheet's grid, by pipeline id: Floyd-Steinberg above Atkinson, so the
/// panels in a column differ only by kernel.
const SHEET: [[u8; 4]; 2] = [[0, 1, 4, 5], [2, 3, 6, 7]];
const SHEET_GAP: usize = 8;
const SHEET_GAP_GRAY: u8 = 128;

const USAGE: &str = "usage: dither-compare [--out DIR] [--portrait] [--limit N] [--match TEXT] [--no-builtin] [PATH...]

Renders pictures through every dither pipeline and times the pipelines.

  PATH          a PNG or JPEG file, or an EPUB, whose pictures are rendered
  --out DIR     where the PNGs go (default target/dither-compare)
  --portrait    fit to the portrait page box, not the landscape one
  --limit N     most pictures taken from one EPUB (default 12)
  --match TEXT  take only an EPUB's pictures whose path holds TEXT
  --no-builtin  leave out the built-in charts and the repository's fixtures";

struct Args {
    out: PathBuf,
    portrait: bool,
    limit: usize,
    filter: Option<String>,
    builtin: bool,
    paths: Vec<PathBuf>,
}

impl Args {
    fn parse(args: impl Iterator<Item = String>) -> Result<Option<Self>, String> {
        let mut parsed = Self {
            out: PathBuf::from("target/dither-compare"),
            portrait: false,
            limit: 12,
            filter: None,
            builtin: true,
            paths: Vec::new(),
        };
        let mut args = args;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--out" => parsed.out = PathBuf::from(args.next().ok_or("--out needs a path")?),
                "--portrait" => parsed.portrait = true,
                "--limit" => {
                    parsed.limit = args
                        .next()
                        .and_then(|value| value.parse().ok())
                        .ok_or("--limit needs a number")?
                }
                "--match" => parsed.filter = Some(args.next().ok_or("--match needs text")?),
                "--no-builtin" => parsed.builtin = false,
                "--help" | "-h" => return Ok(None),
                option if option.starts_with("--") => {
                    return Err(format!("unknown option: {option}\n{USAGE}"))
                }
                path => parsed.paths.push(PathBuf::from(path)),
            }
        }
        Ok(Some(parsed))
    }
}

/// A picture as the ditherer gets it: gray rows at the size layout fitted.
struct Picture {
    name: String,
    /// Where it came from and how it decoded, for the report.
    note: String,
    width: u32,
    height: u32,
    luma: Vec<u8>,
}

fn parse_args_or_print_help(
    args: impl Iterator<Item = String>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<Option<Args>, ExitCode> {
    match Args::parse(args) {
        Ok(Some(args)) => Ok(Some(args)),
        Ok(None) => {
            if let Err(error) = writeln!(stdout, "{USAGE}") {
                let _ = writeln!(stderr, "{error}");
                return Err(ExitCode::FAILURE);
            }
            Ok(None)
        }
        Err(message) => {
            let _ = writeln!(stderr, "{message}");
            Err(ExitCode::from(2))
        }
    }
}

fn main() -> ExitCode {
    let args = match parse_args_or_print_help(
        std::env::args().skip(1),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ) {
        Ok(Some(args)) => args,
        Ok(None) => return ExitCode::SUCCESS,
        Err(code) => return code,
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), Box<dyn Error>> {
    let page_box = PageBox::for_portrait(args.portrait);
    let column = (page_box.right - page_box.left) as u32;
    let rows = (page_box.bottom - page_box.top) as u32;
    println!(
        "Panel {} x {}, {} page box {column} x {rows}.",
        display::WIDTH,
        display::HEIGHT,
        if args.portrait {
            "portrait"
        } else {
            "landscape"
        },
    );

    let mut pictures = Vec::new();
    let mut skipped = Vec::new();
    if args.builtin {
        pictures.extend(charts(page_box));
        for (name, bytes) in FIXTURES {
            match decode(bytes, page_box) {
                Ok(picture) => pictures.push(picture.named(name)),
                Err(reason) => skipped.push(format!("{name}: {reason}")),
            }
        }
    }
    for path in &args.paths {
        load_path(path, &args, page_box, &mut pictures, &mut skipped)?;
    }
    name_apart(&mut pictures);

    fs::create_dir_all(&args.out)?;
    println!();
    println!("Black pixels, percent, by pipeline id:");
    println!(
        "{:<44} {:>9}  0     1     2     3     4     5     6     7",
        "picture", "size"
    );
    for picture in &pictures {
        let panels: Vec<Vec<u8>> = DitherPipeline::ALL
            .into_iter()
            .map(|pipeline| dither(picture, pipeline))
            .collect();
        write_gray(
            &args.out.join(format!("{}-gray.png", picture.name)),
            picture.width as usize,
            &picture.luma,
        )?;
        for (pipeline, panel) in DitherPipeline::ALL.into_iter().zip(&panels) {
            let path = args
                .out
                .join(format!("{}-{}.png", picture.name, slug(pipeline)));
            write_gray(&path, picture.width as usize, panel)?;
        }
        let (width, sheet) = sheet(picture, &panels);
        write_gray(
            &args.out.join(format!("{}-sheet.png", picture.name)),
            width,
            &sheet,
        )?;
        let black: Vec<String> = panels
            .iter()
            .map(|panel| {
                let black = panel.iter().filter(|&&pixel| pixel == 0).count();
                format!("{:5.1}", black as f64 * 100.0 / panel.len() as f64)
            })
            .collect();
        println!(
            "{:<44} {:>4}x{:<4} {}",
            picture.name,
            picture.width,
            picture.height,
            black.join(" ")
        );
    }

    println!();
    println!("Pipelines, and the firmware features that select each:");
    for pipeline in DitherPipeline::ALL {
        println!("  {:<44} {}", caption(pipeline), features(pipeline));
    }
    println!();
    println!("Notes:");
    for picture in &pictures {
        println!("  {}: {}", picture.name, picture.note);
    }
    for line in &skipped {
        println!("  skipped {line}");
    }
    println!();
    print_timing(column);
    println!();
    println!(
        "Wrote {} picture(s) to {}: NAME-gray.png (before dithering), NAME-<pipeline>.png, and NAME-sheet.png (all eight, captioned).",
        pictures.len(),
        args.out.display()
    );
    println!("View them at 100%: scaling a halftone invents patterns that are not there.");
    Ok(())
}

impl Picture {
    fn named(mut self, name: &str) -> Self {
        self.name = name.into();
        self
    }
}

/// Adds the picture a file holds, or every picture an EPUB holds, up to the
/// limit. A picture the device would not show is listed as skipped.
fn load_path(
    path: &Path,
    args: &Args,
    page_box: PageBox,
    pictures: &mut Vec<Picture>,
    skipped: &mut Vec<String>,
) -> Result<(), Box<dyn Error>> {
    let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let stem = file_stem(&path.to_string_lossy());
    let is_epub = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("epub"));
    if !is_epub {
        match decode(&bytes, page_box) {
            Ok(picture) => pictures.push(picture.named(&stem)),
            Err(reason) => skipped.push(format!("{}: {reason}", path.display())),
        }
        return Ok(());
    }
    let zip = ZipArchive::new(&bytes).map_err(|error| format!("{}: {error:?}", path.display()))?;
    let mut taken = 0;
    for entry in zip.entries().flatten() {
        let wanted = args
            .filter
            .as_deref()
            .is_none_or(|text| entry.name.contains(text));
        if !is_image_path(entry.name) || !wanted {
            continue;
        }
        if taken == args.limit {
            skipped.push(format!(
                "{}: more pictures than --limit {}",
                path.display(),
                args.limit
            ));
            break;
        }
        let decoded = decode_epub_entry(&zip, entry, bytes.len(), page_box);
        match decoded {
            Ok(picture) => {
                taken += 1;
                let name = format!("{stem}-{taken:02}-{}", file_stem(entry.name));
                pictures.push(picture.named(&name));
            }
            Err(reason) => skipped.push(format!("{} in {}: {reason}", entry.name, path.display())),
        }
    }
    Ok(())
}

/// Reads and decodes one EPUB image entry, applying the device's 4 MiB limit
/// to deflated entries and rejecting invalid headers before allocating. Stored
/// entries remain eligible regardless of the deflated limit, matching
/// `storage::image_decode`.
fn decode_epub_entry(
    zip: &ZipArchive<'_>,
    entry: ZipEntry<'_>,
    archive_len: usize,
    page_box: PageBox,
) -> Result<Picture, String> {
    match entry.compression_method {
        0 => {
            if entry.compressed_size != entry.uncompressed_size
                || entry.uncompressed_size as usize > archive_len
            {
                return Err(format!("{:?}", ZipError::BadLocalHeader));
            }
        }
        8 => {
            if entry.uncompressed_size > DEVICE_DEFLATED_MAX_BYTES {
                return Err(format!(
                    "deflated image is {} bytes, over the device's {} byte limit",
                    entry.uncompressed_size, DEVICE_DEFLATED_MAX_BYTES
                ));
            }
        }
        _ => return Err(format!("{:?}", ZipError::UnsupportedCompression)),
    }
    let mut file = vec![0u8; entry.uncompressed_size as usize];
    let len = zip
        .read_entry(entry, &mut file)
        .map_err(|error| format!("{error:?}"))?;
    decode(&file[..len], page_box)
}

const MAX_FILE_NAME_BYTES: usize = 255;
// Enough for `-{u32::MAX}` when numbering duplicate stems.
const MAX_COPY_SUFFIX_BYTES: usize = 1 + 10;

fn max_picture_name_bytes() -> usize {
    let longest_slug = DitherPipeline::ALL
        .into_iter()
        .map(|pipeline| slug(pipeline).len())
        .max()
        .unwrap_or(0)
        .max("sheet".len())
        .max("gray".len());
    MAX_FILE_NAME_BYTES - MAX_COPY_SUFFIX_BYTES - 1 - longest_slug - ".png".len()
}

fn bound_name(name: &mut String, limit: usize) {
    if name.len() > limit {
        let mut end = limit;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
}

/// Give pictures that share a name a number each (`home`, `home-2`), so one
/// does not write over another's files, and bound every name so the longest
/// output file name fits within 255 bytes.
fn name_apart(pictures: &mut [Picture]) {
    let limit = max_picture_name_bytes();
    for picture in pictures.iter_mut() {
        bound_name(&mut picture.name, limit);
    }
    for at in 1..pictures.len() {
        let (before, rest) = pictures.split_at_mut(at);
        let Some(picture) = rest.first_mut() else {
            return;
        };
        let stem = picture.name.clone();
        let mut copy: u32 = 1;
        while before
            .iter()
            .any(|other| other.name.eq_ignore_ascii_case(&picture.name))
        {
            copy += 1;
            picture.name = format!("{stem}-{copy}");
        }
    }
}

/// A path's file name without its extension, kept to characters that are
/// safe in a file name.
fn file_stem(path: &str) -> String {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let safe: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if safe.is_empty() {
        "picture".into()
    } else {
        safe
    }
}

/// The size this tool gives a picture of `width` x `height` in `page_box`,
/// inferred from dimensions alone: inline when `fits_inline` holds, and block
/// otherwise. For standalone files there is no paragraph context. For EPUB
/// entries, XHTML paragraph layout is not parsed, so a small picture standing
/// alone in an EPUB paragraph is shown at its inline size here rather than the
/// block size the device uses.
fn fit(page_box: PageBox, width: u32, height: u32) -> (u32, u32, &'static str) {
    if fits_inline(width, height) {
        let (width, height) = fit_inline_image(page_box, width, height);
        (u32::from(width), u32::from(height), "inside a line")
    } else {
        let (width, height) = fit_image(page_box, width, height);
        (u32::from(width), u32::from(height), "as a block")
    }
}

/// Reuses one prepared inflate scratch for the whole process instead of
/// leaking a `DecompressorOxide` per PNG decode attempt. `PngDecoder` calls
/// `begin_zlib()` for each stream, resetting the decompressor even after a
/// previous decode failed.
fn with_png_inflate<T>(f: impl FnOnce(&mut ZipInflateScratch) -> T) -> T {
    static INFLATE: OnceLock<Mutex<Box<ZipInflateScratch>>> = OnceLock::new();
    let mutex = INFLATE.get_or_init(|| {
        let mut inflate = Box::new(ZipInflateScratch::new());
        inflate.prepare(Box::leak(Box::new(DecompressorOxide::new())));
        Mutex::new(inflate)
    });
    let mut guard = mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

/// Decodes a PNG or JPEG to gray rows at its fitted size, with the
/// firmware's decoder and the device's scratch. `Err` says why the device
/// would show its placeholder.
fn decode(bytes: &[u8], page_box: PageBox) -> Result<Picture, String> {
    let is_png = bytes.starts_with(&[0x89, b'P', b'N', b'G']);
    let (source_w, source_h) = if is_png {
        let info = png::probe(bytes).map_err(|error| format!("PNG probe: {error:?}"))?;
        info.check()
            .map_err(|error| format!("PNG the device does not decode: {error:?}"))?;
        (info.width, info.height)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        let info = jpeg::probe(bytes).map_err(|error| format!("JPEG probe: {error:?}"))?;
        info.check()
            .map_err(|error| format!("JPEG the device does not decode: {error:?}"))?;
        (info.width, info.height)
    } else {
        return Err("neither a PNG nor a JPEG".into());
    };
    let (width, height, place) = fit(page_box, source_w, source_h);

    let mut window = vec![0xA5u8; DEVICE_WINDOW_BYTES];
    let reserved = Ditherer::scratch_bytes(width) + Ditherer::packed_len(width);
    let scratch = window
        .get_mut(reserved..)
        .ok_or("no room in the device's window")?;
    let mut luma = Vec::with_capacity((width * height) as usize);
    let mut sink = |y: u32, row: &[u8]| -> Result<(), SinkError> {
        if y < height {
            luma.extend_from_slice(row);
        }
        Ok(())
    };
    let kind = if is_png {
        with_png_inflate(|inflate| {
            let mut decoder = PngDecoder::new(scratch, width, height)
                .map_err(|error| format!("PNG the device has no room for: {error:?}"))?;
            for chunk in bytes.chunks(1024) {
                decoder
                    .feed(inflate, chunk, &mut sink)
                    .map_err(|error| format!("PNG decode: {error:?}"))?;
            }
            decoder
                .finish(inflate, &mut sink)
                .map_err(|error| format!("PNG decode: {error:?}"))?;
            Ok::<_, String>(())
        })?;
        "PNG"
    } else {
        let total_len = u32::try_from(bytes.len()).map_err(|_| "JPEG exceeds 4 GiB")?;
        let mut input = vec![0u8; DEVICE_INPUT_BYTES];
        let mut read_at = |offset: u32, into: &mut [u8]| -> Result<(), JpegError> {
            let start = offset as usize;
            let from = start
                .checked_add(into.len())
                .and_then(|end| bytes.get(start..end))
                .ok_or(JpegError::Truncated)?;
            into.copy_from_slice(from);
            Ok(())
        };
        let quality = jpeg::decode_from_reader(
            scratch,
            &mut input,
            total_len,
            (width, height),
            &mut read_at,
            &|| false,
            &mut sink,
        )
        .map_err(|error| format!("JPEG decode: {error:?}"))?;
        match quality {
            JpegDecodeQuality::Full => "JPEG",
            JpegDecodeQuality::DcOnly => "progressive JPEG, DC only as on the device",
        }
    };
    if luma.len() != (width * height) as usize {
        return Err("the decoder gave too few rows".into());
    }
    Ok(Picture {
        name: String::new(),
        note: format!("{kind}, {source_w} x {source_h} shown {width} x {height} {place}"),
        width,
        height,
        luma,
    })
}

/// The built-in charts, drawn at the page box's full size. They stand in
/// for kinds of picture the repository has none of.
fn charts(page_box: PageBox) -> Vec<Picture> {
    // The widest and the tallest an image block is shown.
    let (width, _) = fit_image(page_box, 1 << 20, 1);
    let (_, height) = fit_image(page_box, 1, 1 << 20);
    let (width, height) = (u32::from(width), u32::from(height));
    let chart = |name: &str, note: &str, pixel: &dyn Fn(u32, u32) -> u8| Picture {
        name: name.into(),
        note: format!("built-in chart, {note}"),
        width,
        height,
        luma: (0..height)
            .flat_map(|y| (0..width).map(move |x| pixel(x, y)))
            .collect(),
    };
    vec![
        chart(
            "chart-tones",
            "five bands: a full ramp, 16 steps, shadows 0 to 64, mids 96 to 160, highlights 192 to 255",
            &|x, y| tones(x, y, width, height),
        ),
        chart(
            "chart-hatching",
            "an engraving stand-in: one-pixel lines on off-white paper, darker to fainter across, three hatchings down",
            &|x, y| hatching(x, y, width, height),
        ),
        chart(
            "chart-photo",
            "a photo stand-in: shaded spheres on a graded ground, with grain",
            &|x, y| photo(x, y, width, height),
        ),
    ]
}

/// A value in 0..=255 that looks random and depends only on the pixel.
fn grain(x: u32, y: u32) -> u32 {
    let mut hash = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA6B);
    hash ^= hash >> 15;
    hash = hash.wrapping_mul(0x2C1B_3C6D);
    hash ^= hash >> 12;
    hash & 0xFF
}

fn tones(x: u32, y: u32, width: u32, height: u32) -> u8 {
    let across = |from: u32, to: u32| from + (to - from) * x / (width - 1).max(1);
    let level = match y * 5 / height {
        0 => across(0, 255),
        1 => (x * 16 / width) * 17,
        2 => across(0, 64),
        3 => across(96, 160),
        _ => across(192, 255),
    };
    level as u8
}

fn hatching(x: u32, y: u32, width: u32, height: u32) -> u8 {
    // Paper a scan leaves off white and uneven, all of it at or above the
    // white point.
    let paper = 242 + grain(x, y) % 12;
    let line = [30, 110, 170, 200, 220][(x * 5 / width).min(4) as usize];
    let inked = match y * 3 / height {
        0 => (x + y).is_multiple_of(3),
        1 => (x + y).is_multiple_of(6) || (x + 6 * height - y).is_multiple_of(6),
        _ => (x + 2 * y).is_multiple_of(9),
    };
    if inked {
        line
    } else {
        paper as u8
    }
}

fn photo(x: u32, y: u32, width: u32, height: u32) -> u8 {
    let (fx, fy) = (x as f32, y as f32);
    let (w, h) = (width as f32, height as f32);
    // A ground that darkens toward the bottom.
    let mut level = 225.0 - 150.0 * fy / h;
    let spheres = [
        (0.25 * w, 0.45 * h, 0.30 * h, 235.0),
        (0.58 * w, 0.60 * h, 0.22 * h, 150.0),
        (0.82 * w, 0.35 * h, 0.16 * h, 70.0),
    ];
    for (cx, cy, radius, albedo) in spheres {
        let (dx, dy) = ((fx - cx) / radius, (fy - cy) / radius);
        let inside = 1.0 - dx * dx - dy * dy;
        if inside > 0.0 {
            // Lit from the upper left.
            let facing = (-0.5 * dx - 0.6 * dy + 0.62 * inside.sqrt()).max(0.0);
            level = albedo * (0.12 + 0.88 * facing);
        }
    }
    let grained = level + (grain(x, y) as f32 - 127.5) / 16.0;
    grained.clamp(0.0, 255.0) as u8
}

/// A picture's rows through `pipeline`, a byte a pixel: 0 black, 255 white.
fn dither(picture: &Picture, pipeline: DitherPipeline) -> Vec<u8> {
    let width = picture.width as usize;
    let mut scratch = vec![0xA5u8; Ditherer::scratch_bytes(picture.width)];
    let mut ditherer =
        PipelineDitherer::new(&mut scratch, picture.width, pipeline).expect("scratch is sized");
    let mut packed = vec![0u8; Ditherer::packed_len(picture.width)];
    let mut pixels = Vec::with_capacity(picture.luma.len());
    for row in picture.luma.chunks_exact(width) {
        ditherer.row(row, &mut packed).expect("row is the width");
        pixels.extend((0..width).map(|x| {
            if packed[x / 8] & (0x80 >> (x % 8)) != 0 {
                255u8
            } else {
                0
            }
        }));
    }
    pixels
}

fn slug(pipeline: DitherPipeline) -> String {
    let mut parts = Vec::new();
    if pipeline.tone_curve {
        parts.push("curve");
    }
    if pipeline.atkinson {
        parts.push("atkinson");
    }
    if pipeline.sharpen {
        parts.push("sharpen");
    }
    if parts.is_empty() {
        parts.push("default");
    }
    format!("{}-{}", pipeline.id(), parts.join("-"))
}

fn caption(pipeline: DitherPipeline) -> String {
    format!(
        "{} {}, {}{}{}",
        pipeline.id(),
        if pipeline.tone_curve {
            "curve"
        } else {
            "stretch"
        },
        if pipeline.atkinson {
            "Atkinson"
        } else {
            "Floyd-Steinberg"
        },
        if pipeline.sharpen { ", sharpen" } else { "" },
        if pipeline == DitherPipeline::DEFAULT {
            " (default)"
        } else {
            ""
        },
    )
}

fn features(pipeline: DitherPipeline) -> String {
    let mut parts = Vec::new();
    if pipeline.tone_curve {
        parts.push("dither-tone-curve");
    }
    if pipeline.atkinson {
        parts.push("dither-atkinson");
    }
    if pipeline.sharpen {
        parts.push("dither-sharpen");
    }
    if parts.is_empty() {
        "(none)".into()
    } else {
        parts.join(",")
    }
}

/// A caption's pixels, `width` across, in the panel's small face.
fn caption_rows(text: &str, width: usize, rows: usize) -> Vec<u8> {
    let font = literata_small(FontStyle::Regular);
    let mut fb = Box::new(Framebuffer::new());
    fb.clear(true);
    draw_text(&mut fb, font, text, 2, i16::from(font.baseline) + 2, false);
    (0..rows)
        .flat_map(|y| {
            let fb = &fb;
            (0..width).map(move |x| {
                if x >= display::WIDTH || y >= display::HEIGHT || fb.pixel(x, y) {
                    255u8
                } else {
                    0
                }
            })
        })
        .collect()
}

/// All eight panels on one sheet, captioned, in [`SHEET`]'s grid. Returns
/// the sheet's width and its pixels.
fn sheet(picture: &Picture, panels: &[Vec<u8>]) -> (usize, Vec<u8>) {
    let font = literata_small(FontStyle::Regular);
    let caption_height = usize::from(font.line_height) + 4;
    let widest_caption = DitherPipeline::ALL
        .into_iter()
        .map(|pipeline| usize::from(measure_text(font, &caption(pipeline))) + 4)
        .max()
        .unwrap_or(0);
    let (width, height) = (picture.width as usize, picture.height as usize);
    let cell_w = width.max(widest_caption).min(display::WIDTH);
    let cell_h = caption_height + height;
    let sheet_w = SHEET_GAP + SHEET[0].len() * (cell_w + SHEET_GAP);
    let sheet_h = SHEET_GAP + SHEET.len() * (cell_h + SHEET_GAP);
    let mut pixels = vec![SHEET_GAP_GRAY; sheet_w * sheet_h];
    for (grid_y, ids) in SHEET.iter().enumerate() {
        for (grid_x, &id) in ids.iter().enumerate() {
            let pipeline = DitherPipeline::from_id(id);
            let left = SHEET_GAP + grid_x * (cell_w + SHEET_GAP);
            let top = SHEET_GAP + grid_y * (cell_h + SHEET_GAP);
            let mut paste = |top: usize, rows: &[u8], row_width: usize| {
                for (y, row) in rows.chunks_exact(row_width).enumerate() {
                    let at = (top + y) * sheet_w + left;
                    pixels[at..at + cell_w].fill(255);
                    pixels[at..at + row_width].copy_from_slice(row);
                }
            };
            let caption = caption_rows(&caption(pipeline), cell_w, caption_height);
            paste(top, &caption, cell_w);
            paste(top + caption_height, &panels[usize::from(id)], width);
        }
    }
    (sheet_w, pixels)
}

fn write_gray(path: &Path, width: usize, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    let file = fs::File::create(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut encoder = ::png::Encoder::new(
        BufWriter::new(file),
        width as u32,
        (pixels.len() / width) as u32,
    );
    encoder.set_color(::png::ColorType::Grayscale);
    encoder.set_depth(::png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    writer.finish()?;
    Ok(())
}

/// Nanoseconds a row of `width` pixels takes through `pipeline`: the best
/// of several runs over the photo chart, which has no flat areas for a
/// branch predictor to learn.
fn time_pipeline(pipeline: DitherPipeline, width: u32) -> f64 {
    const ROWS: u32 = 512;
    const PASSES: u32 = 8;
    let luma: Vec<u8> = (0..ROWS)
        .flat_map(|y| (0..width).map(move |x| photo(x, y, width, ROWS)))
        .collect();
    let mut scratch = vec![0u8; Ditherer::scratch_bytes(width)];
    let mut packed = vec![0u8; Ditherer::packed_len(width)];
    let mut best = f64::MAX;
    for _ in 0..9 {
        let mut ditherer =
            PipelineDitherer::new(&mut scratch, width, pipeline).expect("scratch is sized");
        let started = Instant::now();
        for _ in 0..PASSES {
            for row in luma.chunks_exact(width as usize) {
                ditherer
                    .row(black_box(row), &mut packed)
                    .expect("row is the width");
                black_box(&packed);
            }
        }
        let per_row = started.elapsed().as_nanos() as f64 / f64::from(ROWS * PASSES);
        best = best.min(per_row);
    }
    best
}

fn print_timing(width: u32) {
    println!("Host time to dither one row of {width} pixels, best of 9 runs:");
    if cfg!(debug_assertions) {
        println!("  (a debug build: these figures mean nothing, run with --release)");
    }
    let times: Vec<f64> = DitherPipeline::ALL
        .into_iter()
        .map(|pipeline| time_pipeline(pipeline, width))
        .collect();
    for (pipeline, time) in DitherPipeline::ALL.into_iter().zip(&times) {
        println!(
            "  {:<44} {:>7.0} ns/row {:>5.2} ns/pixel  {:>4.2}x default",
            caption(pipeline),
            time,
            time / f64::from(width),
            time / times[0]
        );
    }
    println!(
        "  A rough guide to the relative cost only. The device figure is owed: its core is far"
    );
    println!("  slower, and a row's JPEG decode there costs more than its dither.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_panel_holds_the_bits_the_firmware_ditherer_stores() {
        // The emulator selects no dither feature, so `Ditherer` here is the
        // default build's.
        assert_eq!(DitherPipeline::BUILD, DitherPipeline::DEFAULT);
        for portrait in [false, true] {
            let page_box = PageBox::for_portrait(portrait);
            for picture in charts(page_box)
                .into_iter()
                .chain(FIXTURES.map(|(_, bytes)| decode(bytes, page_box).expect("fixture decodes")))
            {
                let width = picture.width as usize;
                let mut scratch = vec![0xA5u8; Ditherer::scratch_bytes(picture.width)];
                let mut ditherer = Ditherer::new(&mut scratch, picture.width).expect("ditherer");
                let mut packed = vec![0u8; Ditherer::packed_len(picture.width)];
                let panel = dither(&picture, DitherPipeline::DEFAULT);
                for (row, shown) in picture
                    .luma
                    .chunks_exact(width)
                    .zip(panel.chunks_exact(width))
                {
                    ditherer.row(row, &mut packed).expect("row");
                    let stored: Vec<u8> = (0..width)
                        .map(|x| {
                            if packed[x / 8] & (0x80 >> (x % 8)) != 0 {
                                255
                            } else {
                                0
                            }
                        })
                        .collect();
                    assert_eq!(shown, stored);
                }
            }
        }
    }

    #[test]
    fn every_built_in_picture_renders_through_every_pipeline() {
        for portrait in [false, true] {
            let page_box = PageBox::for_portrait(portrait);
            let column = (page_box.right - page_box.left) as u32;
            let mut pictures = charts(page_box);
            assert_eq!(pictures.len(), 3);
            for (name, bytes) in FIXTURES {
                pictures.push(
                    decode(bytes, page_box)
                        .expect("fixture decodes")
                        .named(name),
                );
            }
            for picture in &pictures {
                assert!(
                    picture.width <= column && picture.height > 0,
                    "{}",
                    picture.name
                );
                let size = (picture.width * picture.height) as usize;
                assert_eq!(picture.luma.len(), size, "{}", picture.name);
                let panels: Vec<Vec<u8>> = DitherPipeline::ALL
                    .into_iter()
                    .map(|pipeline| dither(picture, pipeline))
                    .collect();
                for panel in &panels {
                    assert_eq!(panel.len(), size);
                    assert!(panel.iter().all(|&pixel| pixel == 0 || pixel == 255));
                }
                let (width, sheet) = sheet(picture, &panels);
                assert!(width >= 4 * picture.width as usize);
                assert_eq!(sheet.len() % width, 0);
                assert!(sheet.len() / width >= 2 * picture.height as usize);
            }
            // The charts fill the page box and use the whole gray range.
            for chart in &pictures[..3] {
                assert_eq!(chart.width, column, "{}", chart.name);
                assert!(chart.luma.iter().any(|&luma| luma < 40), "{}", chart.name);
                assert!(chart.luma.iter().any(|&luma| luma > 235), "{}", chart.name);
            }
        }
    }

    #[test]
    fn a_small_fixture_is_fitted_as_it_is_inside_a_line() {
        let symbol = decode(FIXTURES[3].1, PageBox::LANDSCAPE).expect("symbol decodes");
        assert_eq!((symbol.width, symbol.height), (17, 12));
        assert!(symbol.note.contains("inside a line"), "{}", symbol.note);
        let marker = decode(FIXTURES[0].1, PageBox::LANDSCAPE).expect("marker decodes");
        assert!(marker.note.contains("as a block"), "{}", marker.note);
    }

    #[test]
    fn what_the_device_would_not_show_is_refused_with_a_reason() {
        assert!(decode(b"GIF89a", PageBox::LANDSCAPE)
            .err()
            .is_some_and(|reason| reason.contains("neither")));
        let cut = &FIXTURES[0].1[..200];
        assert!(decode(cut, PageBox::LANDSCAPE).is_err());
    }

    #[test]
    fn names_are_safe_file_names_and_say_the_pipeline() {
        assert_eq!(
            file_stem("OEBPS/images/plate 3 (final).JPG"),
            "plate-3--final-"
        );
        assert_eq!(file_stem("cover.png"), "cover");
        assert_eq!(file_stem(".png"), "picture");
        let slugs: Vec<String> = DitherPipeline::ALL.into_iter().map(slug).collect();
        assert_eq!(slugs[0], "0-default");
        assert_eq!(slugs[7], "7-curve-atkinson-sharpen");
        assert_eq!(
            features(DitherPipeline::from_id(6)),
            "dither-atkinson,dither-sharpen"
        );
        assert_eq!(features(DitherPipeline::DEFAULT), "(none)");
    }

    #[test]
    fn pictures_that_share_a_name_are_numbered_apart() {
        let picture = |name: &str| Picture {
            name: name.to_string(),
            note: String::new(),
            width: 1,
            height: 1,
            luma: vec![0],
        };
        let mut pictures = [
            picture("home"),
            picture("home-2"),
            picture("home"),
            picture("plate"),
            picture("home"),
        ];
        name_apart(&mut pictures);
        let names: Vec<&str> = pictures.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["home", "home-2", "home-3", "plate", "home-4"]);

        let long_standalone = "a".repeat(240);
        let long_epub = format!("{}-01-{}", "b".repeat(180), "c".repeat(100));
        let mut long_pictures = [
            picture(&long_standalone),
            picture(&long_standalone),
            picture(&long_epub),
        ];
        name_apart(&mut long_pictures);
        assert_ne!(long_pictures[0].name, long_pictures[1].name);
        let longest_slug = DitherPipeline::ALL
            .into_iter()
            .map(slug)
            .max_by_key(String::len)
            .unwrap();
        for p in &long_pictures {
            let file_name = format!("{}-{longest_slug}.png", p.name);
            assert!(
                file_name.len() <= MAX_FILE_NAME_BYTES,
                "{} is {} bytes",
                file_name,
                file_name.len()
            );
        }
    }

    #[test]
    fn arguments_parse() {
        let parse = |args: &[&str]| Args::parse(args.iter().map(|arg| String::from(*arg)));
        let args = parse(&[
            "--portrait",
            "--limit",
            "3",
            "--match",
            "plate",
            "a.epub",
            "b.png",
        ])
        .expect("parses")
        .expect("not help");
        assert!(args.portrait && args.builtin);
        assert_eq!(args.limit, 3);
        assert_eq!(args.filter.as_deref(), Some("plate"));
        assert_eq!(args.paths.len(), 2);
        assert_eq!(args.out, PathBuf::from("target/dither-compare"));
        assert!(matches!(parse(&["--help"]), Ok(None)));
        assert!(matches!(parse(&["-h"]), Ok(None)));
        assert!(parse(&["--limit"]).is_err());
        assert!(parse(&["--nope"]).is_err());
    }

    #[test]
    fn help_prints_usage_to_stdout_and_exits_successfully() {
        for flag in ["--help", "-h"] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let result = parse_args_or_print_help(
                std::iter::once(String::from(flag)),
                &mut stdout,
                &mut stderr,
            );
            assert!(matches!(result, Ok(None)), "{flag}");
            assert!(
                String::from_utf8_lossy(&stdout).contains("usage: dither-compare"),
                "{flag}: {:?}",
                String::from_utf8_lossy(&stdout)
            );
            assert!(stderr.is_empty(), "{flag}");
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = parse_args_or_print_help(
            std::iter::once(String::from("--nope")),
            &mut stdout,
            &mut stderr,
        );
        assert!(matches!(result, Err(code) if code == ExitCode::from(2)));
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("unknown option"));
    }

    #[test]
    fn pictures_differing_only_by_case_are_numbered_apart() {
        let picture = |name: &str| Picture {
            name: name.to_string(),
            note: String::new(),
            width: 1,
            height: 1,
            luma: vec![0],
        };
        let mut standalone = [picture("A"), picture("a"), picture("A-2"), picture("a")];
        name_apart(&mut standalone);
        let names: Vec<&str> = standalone.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["A", "a-2", "A-2-2", "a-3"]);
        for i in 0..names.len() {
            for j in (i + 1)..names.len() {
                assert!(!names[i].eq_ignore_ascii_case(names[j]));
            }
        }

        let mut epub = [picture("Book-01-Cover"), picture("book-01-cover")];
        name_apart(&mut epub);
        let names: Vec<&str> = epub.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Book-01-Cover", "book-01-cover-2"]);
    }

    fn build_single_entry_zip(
        name: &str,
        method: u16,
        compressed_size: u32,
        uncompressed_size: u32,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let name_bytes = name.as_bytes();
        // Local file header.
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&compressed_size.to_le_bytes());
        out.extend_from_slice(&uncompressed_size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(payload);

        let central_offset = out.len() as u32;
        // Central directory header.
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&compressed_size.to_le_bytes());
        out.extend_from_slice(&uncompressed_size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name_bytes);
        let central_size = out.len() as u32 - central_offset;

        // End of central directory.
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn epub_entries_enforce_deflated_limit_and_guard_allocations() {
        let over = DEVICE_DEFLATED_MAX_BYTES + 1;

        let deflated = build_single_entry_zip("OEBPS/big.png", 8, 2, over, &[0x03, 0x00]);
        let zip = ZipArchive::new(&deflated).expect("valid zip");
        let entry = zip.find("OEBPS/big.png").expect("entry");
        let err = decode_epub_entry(&zip, entry, deflated.len(), PageBox::LANDSCAPE)
            .err()
            .expect("oversized deflated entry refused");
        assert!(err.contains("limit"), "{err}");

        let mut stored_payload = vec![0u8; over as usize];
        stored_payload[..6].copy_from_slice(b"GIF89a");
        let stored = build_single_entry_zip("OEBPS/big.png", 0, over, over, &stored_payload);
        drop(stored_payload);
        let zip = ZipArchive::new(&stored).expect("valid zip");
        let entry = zip.find("OEBPS/big.png").expect("entry");
        let err = decode_epub_entry(&zip, entry, stored.len(), PageBox::LANDSCAPE)
            .err()
            .expect("non-PNG/JPEG stored payload refused by decode");
        assert!(err.contains("neither"), "{err}");

        let unsupported = build_single_entry_zip("OEBPS/big.png", 99, 0, u32::MAX, &[]);
        let zip = ZipArchive::new(&unsupported).expect("valid zip");
        let entry = zip.find("OEBPS/big.png").expect("entry");
        let err = decode_epub_entry(&zip, entry, unsupported.len(), PageBox::LANDSCAPE)
            .err()
            .expect("unsupported method refused");
        assert!(err.contains("UnsupportedCompression"), "{err}");

        let mismatched = build_single_entry_zip("OEBPS/big.png", 0, 1, u32::MAX, &[0]);
        let zip = ZipArchive::new(&mismatched).expect("valid zip");
        let entry = zip.find("OEBPS/big.png").expect("entry");
        let err = decode_epub_entry(&zip, entry, mismatched.len(), PageBox::LANDSCAPE)
            .err()
            .expect("mismatched stored entry refused");
        assert!(err.contains("BadLocalHeader"), "{err}");
    }

    #[test]
    fn reused_png_inflate_recovers_after_failed_decode() {
        let cut = &FIXTURES[0].1[..200];
        let err = decode(cut, PageBox::LANDSCAPE)
            .err()
            .expect("truncated PNG fails");
        assert!(err.contains("PNG decode"), "{err}");
        let symbol = decode(FIXTURES[3].1, PageBox::LANDSCAPE).expect("symbol decodes");
        assert_eq!((symbol.width, symbol.height), (17, 12));
    }
}
