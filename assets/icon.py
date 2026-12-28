"""Draws the logo files: python assets/icon.py

Two squares are two devices, and the empty part is what they share. Every size is
drawn on whole pixels, so the small ones stay sharp. Needs nothing but Python.
"""
import pathlib, struct, zlib

HERE = pathlib.Path(__file__).parent
INK, PAPER = (0, 0, 0), (255, 255, 255)


def mark(size):
    """Side of each square, how much they overlap, and where the first one starts."""
    side = round(size * (0.44 if size <= 24 else 0.4))  # Small icons need less margin.
    over = round(side * 0.45)
    over += (size - 2 * side + over) % 2  # Centered on whole pixels.
    return side, over, (size - 2 * side + over) // 2


def draw(size, corner=0.22):
    """Rows of RGBA pixels: a black tile with the white mark."""
    side, over, a = mark(size)
    b, r, n = a + side - over, size * corner, 8
    rows = []
    for y in range(size):
        row = []
        for x in range(size):
            first = a <= x < a + side and a <= y < a + side
            second = b <= x < b + side and b <= y < b + side
            inside = 0
            for i in range(n * n):
                px, py = x + (i % n + 0.5) / n, y + (i // n + 0.5) / n
                dx, dy = max(r - px, px - size + r, 0), max(r - py, py - size + r, 0)
                inside += dx * dx + dy * dy <= r * r or not (dx and dy)
            row.append((*(PAPER if first != second else INK), round(255 * inside / n / n)))
        rows.append(row)
    return rows


def png(rows):
    size = len(rows)
    data = b"".join(b"\0" + bytes(v for p in row for v in p) for row in rows)
    part = lambda kind, body: struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))
    head = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + part(b"IHDR", head) + part(b"IDAT", zlib.compress(data, 9)) + part(b"IEND", b"")


def bmp(rows):
    """What older parts of Windows expect for small icons."""
    size = len(rows)
    pixels = b"".join(bytes((b, g, r, a)) for row in reversed(rows) for r, g, b, a in row)
    mask = bytes((size + 31) // 32 * 4 * size)
    return struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, len(pixels), 0, 0, 0, 0) + pixels + mask


def ico(sizes):
    images = [(s, png(draw(s)) if s == 256 else bmp(draw(s))) for s in sizes]
    head, at = struct.pack("<HHH", 0, 1, len(images)), 6 + 16 * len(images)
    for s, data in images:
        head += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(data), at)
        at += len(data)
    return head + b"".join(d for _, d in images)


if __name__ == "__main__":
    (HERE / "pcsend.ico").write_bytes(ico([16, 20, 24, 32, 40, 48, 64, 256]))
    # Phones round the corners themselves.
    (HERE / "phone.png").write_bytes(png(draw(180, corner=0)))
