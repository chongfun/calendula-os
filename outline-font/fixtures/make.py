#!/usr/bin/env python3
"""Rebuild the fixtures from Literata (SIL Open Font License 1.1).

    python fixtures/make.py Literata-Regular.ttf 'Literata[opsz,wght].ttf'

Both come from the commit `tools/fontgen_common.py` pins, in `fonts/ttf` and
`fonts/variable`. Needs `fonttools`. The fonts are cut down to a few letters
and lose their hinting programs, which the crate does not read. The OTF has the
outlines of the TTF, so the two can be held to the same built-in face.
"""

import subprocess
import sys
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.t2CharStringPen import T2CharStringPen
from fontTools.ttLib import TTFont

HERE = Path(__file__).resolve().parent
TEXT = "U+0020-007E,U+00E9,U+00FC,U+2013-2014,U+2018-2019,U+201C-201D,U+2026"
# The letters the auto-hinter measures the font by, and a few more.
FEW = "--text= THEZOCQSHLUfijkdbhuvxwzorescnpqgyatl&"


def subset(source: Path, out: Path, letters: str) -> None:
    options = ["--layout-features=kern", "--no-hinting", "--notdef-outline"]
    command = [sys.executable, "-m", "fontTools.subset", str(source), f"--output-file={out}"]
    subprocess.run([*command, letters, *options], check=True)


def to_otf(source: Path, out: Path) -> None:
    font = TTFont(source)
    glyphs = font.getGlyphSet()
    shapes = {}
    for name in font.getGlyphOrder():
        pen = T2CharStringPen(font["hmtx"][name][0], glyphs)
        glyphs[name].draw(pen)
        shapes[name] = pen.getCharString()
    builder = FontBuilder(font=font)
    builder.isTTF = False
    for table in ("glyf", "loca"):
        del font[table]
    builder.setupCFF("LiterataFixture", {}, shapes, {})
    font["maxp"].tableVersion = 0x00005000
    font.sfntVersion = "OTTO"
    font.save(out)


def main() -> None:
    regular, variable = map(Path, sys.argv[1:])
    subset(regular, HERE / "literata.ttf", f"--unicodes={TEXT}")
    to_otf(HERE / "literata.ttf", HERE / "literata.otf")
    subset(variable, HERE / "literata-variable.ttf", FEW)


if __name__ == "__main__":
    main()
