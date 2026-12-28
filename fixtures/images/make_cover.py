"""Draw cover.png, the stand-in cover thumbnail the emulator's cover scenarios show.

A 448x672 portrait cover (2:3, matching the primary PortraitSleep cover box),
so the emulator builds all four pre-dithered slots through CoverScaler: a dark
ground that lightens toward the foot, a sun over three hills, and a pale title
plate with bars for the title and author. 8-bit gray. Standard library only.
Run from the repo root:

    python3.14 -I fixtures/images/make_cover.py
"""

import struct
import zlib

WIDTH, HEIGHT = 448, 672
# Proportional coordinates relative to the original 208x312 design.
SCALE_X = WIDTH / 208.0
SCALE_Y = HEIGHT / 312.0


def write_gray8(path, rows):
    def chunk(kind, body):
        crc = zlib.crc32(kind + body) & 0xFFFFFFFF
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", crc)

    height, width = len(rows), len(rows[0])
    raw = b"".join(b"\x00" + bytes(row) for row in rows)
    with open(path, "wb") as out:
        out.write(b"\x89PNG\r\n\x1a\n")
        out.write(chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0)))
        out.write(chunk(b"IDAT", zlib.compress(raw, 9)))
        out.write(chunk(b"IEND", b""))


def hill(x, centre, half_width, top):
    """The y of a hill's outline at x, or HEIGHT outside it."""
    reach = (x - centre) / half_width
    if abs(reach) >= 1:
        return HEIGHT
    return top + (HEIGHT - top) * reach * reach


def pixel(x, y):
    # Scale into the 208x312 layout coordinate space for crisp edges.
    lx = x / SCALE_X
    ly = y / SCALE_Y
    # The title plate, with bars for two lines of title and one of author.
    if 24 <= lx < 184 and 28 <= ly < 116:
        if x in (int(24 * SCALE_X), int(184 * SCALE_X) - 1) or y in (
            int(28 * SCALE_Y),
            int(116 * SCALE_Y) - 1,
        ):
            return 0
        if 44 <= ly < 54 and 40 <= lx < 168:
            return 0
        if 62 <= ly < 72 and 40 <= lx < 136:
            return 0
        if 92 <= ly < 96 and 40 <= lx < 112:
            return 96
        return 236
    # The sun.
    if (lx - 150) ** 2 + (ly - 168) ** 2 <= 26 * 26:
        return 250
    # Three hills, the nearest darkest.
    for centre, half_width, top, shade in (
        (40 * SCALE_X, 150 * SCALE_X, 236 * SCALE_Y, 24),
        (170 * SCALE_X, 130 * SCALE_X, 214 * SCALE_Y, 70),
        (96 * SCALE_X, 170 * SCALE_X, 196 * SCALE_Y, 120),
    ):
        if y >= hill(x, centre, half_width, top):
            return shade
    # The sky, lighter toward the horizon.
    return 40 + (y * 150) // HEIGHT


def main():
    rows = [[pixel(x, y) for x in range(WIDTH)] for y in range(HEIGHT)]
    write_gray8("fixtures/images/cover.png", rows)


if __name__ == "__main__":
    main()
