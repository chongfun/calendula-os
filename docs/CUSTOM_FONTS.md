# Custom fonts

CalendulaOS supports up to eight optional custom reader typefaces. There are two
ways to add one:

- **On the X4 Pro and the Sticky**, copy the TTF or OTF files to the card. Text is
  drawn in gray, as it is in the built-in typefaces. A Sticky with the SSD2677
  screen controller draws both in black and white.
- **On any reader**, convert the font into a font pack, a `.FNT` file. Text is
  drawn in black and white. The X3 and X4 do not have the memory to open TTF and
  OTF files, so this is the only way there.

Settings shows each one as another Typeface choice, after the built-in typefaces.
Font packs come first and use the name stored in the pack. If the card has no
custom fonts, Settings stays unchanged.

## TTF and OTF files (X4 Pro and Sticky)

1. Make a folder for the typeface inside `/READER/FONTS/`. The folder's name is
   the name Settings shows:

   ```text
   /READER/FONTS/Merriweather/Merriweather-Regular.ttf
   /READER/FONTS/Merriweather/Merriweather-Italic.ttf
   /READER/FONTS/Merriweather/Merriweather-Bold.ttf
   /READER/FONTS/Merriweather/Merriweather-BoldItalic.ttf
   ```

   Create the `READER/FONTS` directories if they do not exist. The files can have
   any names, because the reader looks inside them for the weight and slant.
2. Eject the SD card, insert it into the reader, and reboot.
3. Open Settings and choose the typeface by name.

Only one file is required. A style that is missing uses the closest one there is.
A variable font covers every weight with one file.

- A font file can be up to 5 MB. Larger files are not used. If the four styles add
  up to more than 5 MB, pages that mix them take longer to draw.
- Files placed directly in `/READER/FONTS/`, outside a folder, are ignored.
- Choosing a typeface or size takes a second or two longer the first time than
  with a built-in one. The letters most English pages use are drawn while you
  read. After a wake, the first page with another letter that has not been drawn
  before can take up to a second longer.
- The reader keeps what it has worked out in `/READER/FONTSAVE/`. That folder can
  be deleted, and the reader makes it again.
- Adding a file to the folder or removing one counts as a new typeface, so choose
  it in Settings again.
- If a font file crashes the reader, it leaves these typefaces out at the next
  start and opens the book in Literata. The start after that tries again. Remove
  the file if it keeps happening.

## Install a font pack

1. Pick the font files you want to use. A regular TTF/OTF face is required.
   Italic, bold, and bold italic faces are optional.
2. Make a font pack (for example `CUSTOM.FNT`). The easy way is in the
   browser, on
   [Convert a font](https://chongfun.github.io/calendula-os/fonts.html). Choose
   the files, type a name and download the pack. The page shows how the font
   looks at the three reading sizes. The font files are not uploaded.

   Or build a pack from a checkout of this repo. The file can have any name of
   up to eight letters or digits that ends in `.FNT`, such as `CUSTOM.FNT` or
   `BITTER.FNT`:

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
3. Put the file on the reader. Either:

   - open Wireless on the reader, open the shelf page on a phone or computer,
     and choose the `.fnt` file there, or
   - copy it to `/READER/FONTS/` on the SD card, under any name from step 2.
     Create the `READER/FONTS` directories if they do not exist.
4. Press done on the reader if you used the shelf page, or put the card back
   and restart the reader.
5. Open Settings and choose the custom typeface by name.

## The shelf page

The shelf page looks after one file, `CUSTOM.FNT`. A pack sent there replaces
it, and the page can also remove it. Packs under other file names are not shown
on the page and stay as they are.

The page checks the whole pack before it installs it. A pack that is damaged or
cut off is refused, and the font already on the reader stays. If a book was open
in a font that is replaced or removed, the reader goes back to Literata and
keeps your place.

## Several typefaces

Put each pack in `/READER/FONTS/` under its own file name. The reader lists
them in file name order, so `1SERIF.FNT` comes before `2SANS.FNT`. The Typeface
setting steps through the built-in typefaces, then through the packs in that
order, then through the font folders by name.

The reader remembers the chosen pack by its contents and not by its file name
or its place in the list. Renaming a pack or adding another keeps the choice
after a reboot. If the chosen pack is removed or replaced, the reader goes back
to Literata and keeps your place in the book.

Changing from one pack to another sets the open book again, as any typeface
change does. Replacing a pack with a different font can make books rebuild
their page cache the next time they are opened. That is expected: font metrics
affect line breaks and page counts.

## Kerning

The converter stores each face's kerning pairs in the pack: up to 1,024 pairs
per face, between printable ASCII characters, curly quotes, dashes and the
ellipsis. The reader applies them when it breaks lines and when it draws, so a
custom typeface is spaced the way the built-in ones are. A pack built without
pairs still works and is set at its plain advances.

The reader keeps a face's pairs in RAM while that face is in use. The X4 holds
two faces' pairs and the X3 holds one, so on the X3 a paragraph that switches
between regular and italic reads the pack a little more often.

A firmware that changes how a custom typeface is measured rebuilds cached
books once on next open when a pack is installed, because cache acceptance
checks the pack identity. Cards without a pack keep their caches.

## Page turns

The X4 and X3 draw the next page while you read the current one, so a turn
starts its refresh at once. Pages set in a custom typeface are drawn ahead in
the same way. Pages with images are drawn when you turn to them.

A custom typeface's glyphs are read from the SD card. The X4 and X4 Pro keep
the glyphs of recent pages in RAM, so later pages read fewer of them. The X3
has less free RAM and reads each page's glyphs again.

## Current limits

- The reader lists the first eight typefaces in `/READER/FONTS/` and ignores the
  rest. Packs come first, by file name, and then folders by name.
- Two copies of the same pack are listed once.
- Pack file names are 8.3 names in capitals, such as `BITTER.FNT`.
- The X3 and X4 ignore `.ttf` and `.otf` files on the SD card.
- Missing styles fall back to the closest supplied face while building the pack.
- Keep font licensing in mind. Only install fonts you have the right to use.
- A pack sent from the shelf page can be 16 MB at most.
- The website makes packs in the browser, but does not send them to the reader.
  Send the file through the reader's shelf page or copy it to the SD card.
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
HOST="$(rustc -vV | sed -n 's/^host: //p')"
cd tools/web-fonts
cargo run --release --target "$HOST" --example build -- WEB.FNT Regular.ttf
cargo run --release --target "$HOST" --example build -- --compare TOOL.FNT WEB.FNT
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
font takes precedence over the packs on the SD card.
