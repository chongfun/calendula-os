# Custom fonts

CalendulaOS supports up to eight optional custom reader typefaces. Users do not
copy a raw TTF or OTF file to the device; each font first has to be converted
into CalendulaOS' bounded font pack format, a `.FNT` file.

Settings shows each valid font pack on the card as another Typeface choice,
after the built-in typefaces, using the display name stored in the pack. If no
valid pack is installed, Settings stays unchanged.

## Install a custom font

1. Pick the font files you want to use. A regular TTF/OTF face is required.
   Italic, bold, and bold italic faces are optional.
2. Build a pack from a checkout of this repo. The file can have any name of up
   to eight letters or digits that ends in `.FNT`, such as `CUSTOM.FNT` or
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

## Several packs

Put each pack in `/READER/FONTS/` under its own file name. The reader lists
them in file name order, so `1SERIF.FNT` comes before `2SANS.FNT`. The Typeface
setting steps through the built-in typefaces and then through the packs in that
order.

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

- The reader lists the first eight packs in `/READER/FONTS/` by file name and
  ignores the rest.
- Two copies of the same pack are listed once.
- Pack file names are 8.3 names in capitals, such as `BITTER.FNT`.
- Raw `.ttf` and `.otf` files on the SD card are ignored.
- Missing styles fall back to the closest supplied face while building the pack.
- Keep font licensing in mind. Only install fonts you have the right to use.
- A pack sent from the shelf page can be 16 MB at most.
- The website does not build custom fonts yet; the local converter is the
  current user path.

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
