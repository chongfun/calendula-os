"""Draw cover.png, the stand-in cover thumbnail the emulator's cover scenarios show.

A 208x312 portrait cover, the size of the firmware's cover box, so the
emulator shows it without scaling: a dark ground that lightens toward the
foot, a sun over three hills, and a pale title plate with bars for the
title and author. 8-bit gray. Standard library only. Run from the repo
root:

    python3 -I fixtures/images/make_cover.py
"""

import struct
import zlib

WIDTH, HEIGHT = 208, 312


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
    # The title plate, with bars for two lines of title and one of author.
    if 24 <= x < 184 and 28 <= y < 116:
        if x in (24, 183) or y in (28, 115):
            return 0
        if 44 <= y < 54 and 40 <= x < 168:
            return 0
        if 62 <= y < 72 and 40 <= x < 136:
            return 0
        if 92 <= y < 96 and 40 <= x < 112:
            return 96
        return 236
    # The sun.
    if (x - 150) ** 2 + (y - 168) ** 2 <= 26 * 26:
        return 250
    # Three hills, the nearest darkest.
    for centre, half_width, top, shade in (
        (40, 150, 236, 24),
        (170, 130, 214, 70),
        (96, 170, 196, 120),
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
