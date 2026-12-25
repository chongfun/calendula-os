#!/usr/bin/env python3
"""Rasterize the reading faces in black, gray and white for the X4 Pro.

Writes one file per face to display/src/gray/, which `display::gray` reads.
Glyphs are in the order of the 1-bit tables' codepoints. Advances, kerning and
line heights stay with those tables, so a page breaks in the same places in
gray and in black and white.

FreeType's auto-hinter draws the shapes, because the faces' own hints were made
for black and white. Pillow cannot ask for it, so this needs freetype-py.
"""

import ctypes
import struct
from pathlib import Path

import freetype
from bitmap_pool import BitmapPool
from generate_literata_sizes import codepoints
from generate_merriweather import FONT_DIR as MERRIWEATHER_DIR
from generate_merriweather import FONTS as MERRIWEATHER_FONTS
from generate_merriweather import ensure_fonts as ensure_merriweather

from fontgen_common import ADVANCE_SCALE, FONT_SHA256, LITERATA_BASE, ensure_font

ROOT = Path(__file__).resolve().parents[1]
LITERATA_DIR = ROOT / "tools" / "fonts" / "literata"
OUT = ROOT / "display" / "src" / "gray"

# The FreeType inside freetype-py 2.5.1. Another version can hint differently.
FREETYPE_PIN = (2, 13, 2)

LITERATA_FONTS = [
    ("regular", "Literata-Regular.ttf"),
    ("italic", "Literata-Italic.ttf"),
    ("bold", "Literata-Bold.ttf"),
    ("bold_italic", "Literata-BoldItalic.ttf"),
    ("semibold", "Literata-SemiBold.ttf"),
    ("semibold_italic", "Literata-SemiBoldItalic.ttf"),
]
SIZES = (19, 22, 26)

# The least coverage, of 255, that is drawn gray and black.
GRAY_CUT, BLACK_CUT = 64, 192
WHITE, GRAY, BLACK = 0, 1, 2

# Most pixels are white, so white takes one bit. This keeps the tables about as
# small as the 1-bit ones.
CODES = {WHITE: "0", GRAY: "11", BLACK: "10"}

# Offset (24 bits), width, height, x offset, y offset, shift. Little endian.
RECORD = struct.Struct("<3sBBbbb")


def tone(coverage: int) -> int:
    return BLACK if coverage >= BLACK_CUT else GRAY if coverage >= GRAY_CUT else WHITE


def render(face, code: int, flags: int) -> tuple[int, int, list[list[int]]]:
    """The left and top of `code`'s box from the pen, and its coverage by row."""
    face.load_char(chr(code), flags | freetype.FT_LOAD_NO_BITMAP)
    slot = face.glyph
    slot.render(freetype.FT_RENDER_MODE_NORMAL)
    bitmap = slot.bitmap
    buffer = bytes(bitmap.buffer)
    rows = [
        list(buffer[y * bitmap.pitch : y * bitmap.pitch + bitmap.width]) for y in range(bitmap.rows)
    ]
    return slot.bitmap_left, -slot.bitmap_top, rows


def trim(left: int, top: int, rows: list[list[int]]) -> tuple[int, int, list[list[int]]]:
    """Drop the white edges."""
    inked = [y for y, row in enumerate(rows) if any(row)]
    if not inked:
        return 0, 0, []
    rows = rows[inked[0] : inked[-1] + 1]
    columns = [x for x in range(len(rows[0])) if any(row[x] for row in rows)]
    first, last = columns[0], columns[-1] + 1
    return left + first, top + inked[0], [row[first:last] for row in rows]


def ink_center(left: int, rows: list[list[int]]) -> float | None:
    total = sum(map(sum, rows))
    if not total:
        return None
    return left + sum(v * (x + 0.5) for row in rows for x, v in enumerate(row)) / total


def encode(rows: list[list[int]]) -> bytes:
    bits = "".join(CODES[t] for row in rows for t in row)
    bits += "0" * (-len(bits) % 8)
    return int(bits, 2).to_bytes(len(bits) // 8, "big") if bits else b""


def face_table(face) -> bytes:
    records, pool = [], BitmapPool()
    for code in codepoints():
        left, top, coverage = render(face, code, freetype.FT_LOAD_FORCE_AUTOHINT)
        left, top, rows = trim(left, top, [[tone(v) for v in row] for row in coverage])
        shift = 0
        if rows:
            # Hinting moves the ink sideways, by a pixel or more in places. The shift
            # says how far right to move it back, so the reader can round where
            # the letter really belongs.
            outline_left, _, outline = render(face, code, freetype.FT_LOAD_NO_HINTING)
            want = ink_center(outline_left, outline)
            assert want is not None, f"U+{code:04X} has ink only when hinted"
            shift = round((want - ink_center(left, rows)) * ADVANCE_SCALE)
        width, height = (len(rows[0]), len(rows)) if rows else (0, 0)
        offset = pool.add(encode(rows), width, height)
        records.append(RECORD.pack(offset.to_bytes(3, "little"), width, height, left, top, shift))
    return b"".join(records) + bytes(pool.data)


def open_face(path: Path, px: int, axes: list[int] | None = None):
    face = freetype.Face(str(path))
    face.set_pixel_sizes(0, px)
    if axes:
        coords = (ctypes.c_long * len(axes))(*(axis << 16 for axis in axes))
        error = freetype.FT_Set_Var_Design_Coordinates(face._FT_Face, len(axes), coords)
        if error:
            raise SystemExit(f"{path.name} refused axes {axes}: FreeType error {error}")
    return face


def main() -> None:
    if freetype.version() != FREETYPE_PIN:
        raise SystemExit(
            f"generate_gray needs FreeType {FREETYPE_PIN}, found {freetype.version()}.\n"
            "  Install the pin with: pip install 'freetype-py==2.5.1'"
        )
    for _, name in LITERATA_FONTS:
        ensure_font(LITERATA_DIR / name, f"{LITERATA_BASE}/{name}", FONT_SHA256[name])
    ensure_merriweather()
    OUT.mkdir(parents=True, exist_ok=True)
    total = 0
    for px in SIZES:
        faces = [
            (f"literata_{px}_{style}", open_face(LITERATA_DIR / name, px))
            for style, name in LITERATA_FONTS
        ] + [
            (
                f"merriweather_{px}_{style.lower()}",
                open_face(MERRIWEATHER_DIR / name, px, axes),
            )
            for style, name, axes in MERRIWEATHER_FONTS
        ]
        for name, face in faces:
            table = face_table(face)
            (OUT / f"{name}.bin").write_bytes(table)
            total += len(table)
    print(f"wrote {len(SIZES) * len(faces)} faces, {total:,} bytes, to {OUT}")


if __name__ == "__main__":
    main()
