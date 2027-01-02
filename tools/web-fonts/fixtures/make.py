#!/usr/bin/env python3
"""Rebuild the fixtures from Literata Regular (SIL Open Font License 1.1).

    python fixtures/make.py path/to/Literata-Regular.ttf

Needs `fonttools` and the Pillow that `tools/fontgen_common.py` pins. The fonts
are cut down to a few letters. Beside each one goes what
`tools/build_font_pack.py` makes of it, which the tests hold the studio to.
`plain` has no hinting program, so FreeType's own hinter draws it.
"""

import argparse
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
TOOLS = HERE.parents[1]
sys.path.insert(0, str(TOOLS))

import build_font_pack  # noqa: E402

from fontgen_common import require_pinned_pillow  # noqa: E402

# U+01E8 is not in the font but its parts are, so the shaper puts it together.
TEXT = "U+0020-007E,U+00A0,U+00AD,U+00E9,U+00FC,U+030C,U+2009,U+2013-2014,U+2018-201D,U+2026"
FIXTURES = {
    "hinted": [f"--unicodes={TEXT}"],
    "plain": ["--text=Handgloves &", "--no-hinting"],
}


def subset(source: Path, out: Path, options: list[str]) -> None:
    command = [sys.executable, "-m", "fontTools.subset", str(source), f"--output-file={out}"]
    subprocess.run(
        [*command, "--layout-features=kern,mark,ccmp", "--notdef-outline", *options], check=True
    )


def reference(font: Path) -> str:
    with tempfile.TemporaryDirectory() as directory:
        out = Path(directory) / "CUSTOM.FNT"
        build_font_pack.build_pack(
            argparse.Namespace(
                name="Fixture", regular=font, italic=None, bold=None, bold_italic=None, out=out
            )
        )
        pack = out.read_bytes()
    count = struct.unpack_from("<H", pack, 22)[0]
    codepoints = struct.unpack_from(f"<{count}H", pack, struct.unpack_from("<I", pack, 32)[0])
    lines = [
        "# From tools/build_font_pack.py, by fixtures/make.py.",
        "# size codepoint width height x_offset y_offset advance rows",
        "# size kern left right adjust",
    ]
    for face in (0, 4, 8):
        record = struct.unpack_from("<BBBBIIIIIII", pack, 64 + face * 64)
        size, metrics, bitmap, kerning, pairs = (record[i] for i in (0, 5, 7, 9, 10))
        missing = None
        for index, codepoint in enumerate(codepoints):
            offset, length, *box = struct.unpack_from("<IHBBbbH", pack, metrics + index * 12)
            rows = pack[bitmap + offset : bitmap + offset + length].hex() or "-"
            line = " ".join(map(str, [*box, rows]))
            # Everything the font lacks is the same box, so one is enough.
            if codepoint == 0x25FF:
                missing = line
            lines.append(f"{size} {codepoint:04X} {line}")
        lines = [line for line in lines if not line.endswith(f" {missing}") or " 25FF " in line]
        for index in range(pairs):
            left, right, adjust = struct.unpack_from("<HHh", pack, kerning + index * 6)
            lines.append(f"{size} kern {left:04X} {right:04X} {adjust}")
    return "\n".join(lines) + "\n"


def main() -> None:
    require_pinned_pillow()
    for name, options in FIXTURES.items():
        font = HERE / f"{name}.ttf"
        subset(Path(sys.argv[1]), font, options)
        (HERE / f"{name}.txt").write_text(reference(font))


if __name__ == "__main__":
    main()
