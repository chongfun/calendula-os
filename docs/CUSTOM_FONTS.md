# Custom fonts

CalendulaOS supports one optional custom reader typeface. Users do not copy a raw
TTF or OTF file to the device; the font first has to be converted into
CalendulaOS' bounded `CUSTOM.FNT` format.

When a valid custom font pack is installed, Settings shows it as another
Typeface choice using the display name stored in the pack. If no valid pack is
installed, Settings stays unchanged.

## Install a custom font

1. Pick the font files you want to use. A regular TTF/OTF face is required.
   Italic, bold, and bold italic faces are optional.
2. Make `CUSTOM.FNT`. The easy way is in the browser, on
   [Convert a font](https://chongfun.github.io/calendula-os/fonts.html). Choose
   the files, type a name and download the pack. The page shows how the font
   looks at the three reading sizes. The font files are not uploaded.

   Or build it from a checkout of this repo:

   ```sh
   python3 tools/build_font_pack.py build \
     --regular path/to/Regular.ttf \
     --italic path/to/Italic.ttf \
     --bold path/to/Bold.ttf \
     --bold-italic path/to/BoldItalic.ttf \
     --name "My Typeface" \
     --out CUSTOM.FNT
   ```

   For a regular-only font:

   ```sh
   python3 tools/build_font_pack.py build \
     --regular path/to/Regular.ttf \
     --name "My Typeface" \
     --out CUSTOM.FNT
   ```

   The converter needs Pillow. If your system Python does not have it, install
   it with `python3 -m pip install pillow`, or use the repo's font virtualenv if
   one is present.
3. Copy the generated file to the SD card:

   ```text
   /READER/FONTS/CUSTOM.FNT
   ```

   Create the `READER/FONTS` directories if they do not exist.
4. Eject the SD card, insert it into the reader, and reboot.
5. Open Settings and choose the custom typeface by name.

Replacing `CUSTOM.FNT` with a different font can make books rebuild their page
cache the next time they are opened. That is expected: font metrics affect line
breaks and page counts.

## Current limits

- There is one custom slot: `/READER/FONTS/CUSTOM.FNT`.
- Raw `.ttf` and `.otf` files on the SD card are ignored.
- Missing styles fall back to the closest supplied face while building the pack.
- Keep font licensing in mind. Only install fonts you have the right to use.
- The website makes packs but does not send them to the reader. Copy the file to
  the SD card yourself.
- A variable font is converted at its default weight and width.

## How the two converters compare

Both write the same format, with the same sizes, characters, kerning pairs and
ink cut. The Python tool draws with FreeType and HarfBuzz. The website uses
their Rust ports, `skrifa` and `harfrust`, in `tools/web-fonts`.

The files are not byte for byte the same, because the ports differ from FreeType
in small ways. Measured over every character of seven fonts at all three sizes,
at least 99.5 percent of advances and 96.7 percent of glyph boxes are equal, and
at most 1.5 percent of the ink moves. Kerning is equal. The two packs have
different identities, so changing from one to the other makes books rebuild
their page cache.

To compare them on another font, build a pack with each and run:

```sh
cd tools/web-fonts
cargo run --release --example build -- WEB.FNT Regular.ttf
cargo run --release --example build -- --compare TOOL.FNT WEB.FNT
```

## Developer compile-in path

Firmware developers can also compile the same custom pack into a firmware build.
This is useful for experiments, demos, or hardware batches that should ship with
a specific custom typeface without relying on an SD card file.

```sh
python3 tools/build_font_pack.py build \
  --regular path/to/Regular.ttf \
  --italic path/to/Italic.ttf \
  --bold path/to/Bold.ttf \
  --bold-italic path/to/BoldItalic.ttf \
  --name "My Typeface" \
  --out target/fonts/CUSTOM.FNT

python3 tools/font_pack_to_rust.py \
  target/fonts/CUSTOM.FNT \
  --out display/src/custom_generated.rs

tools/cargo-c3.sh build -p fw-c3 --release --features builtin-custom-font
```

`display/src/custom_generated.rs` is a tracked placeholder in normal builds so
workspace tooling can resolve the optional module. Replace it with the generated
file before enabling `builtin-custom-font`. When enabled, the compiled-in custom
font takes precedence over the SD card `CUSTOM.FNT`.
