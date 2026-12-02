#!/usr/bin/env bash
# LEGACY: Builds the retired artwork in assets/brand. Do not use this script
# to generate the current app icons.
# macOS only: it resizes with `sips` and writes the ICO with Python's
# standard library, so it needs neither ImageMagick nor PIL.
#
#   favicon.ico            16, 32 and 48 px PNG frames
#   favicon-32x32.png      32 px
#   apple-touch-icon.png   180 px
#
# The small sizes (16 to 48 px) use a centered 1040 px crop of the 1254 px
# artwork, so the cards and the arrow fill the icon instead of sitting in a
# black margin. The touch icon keeps the whole artwork.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
source="$root/assets/brand/task-cards-moving-forward.png"
out="$root/crates/board-ui/web/public"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

command -v sips >/dev/null || { echo "make-favicons: needs macOS sips" >&2; exit 1; }
mkdir -p "$out"

sips --cropToHeightWidth 1040 1040 "$source" --out "$tmp/crop.png" >/dev/null
for size in 16 32 48; do
  sips -z "$size" "$size" "$tmp/crop.png" --out "$tmp/icon-$size.png" >/dev/null
done
cp "$tmp/icon-32.png" "$out/favicon-32x32.png"
sips -z 180 180 "$source" --out "$out/apple-touch-icon.png" >/dev/null

# An ICO whose entries are whole PNG files (supported since Windows Vista and
# by every current browser): a 6-byte header, one 16-byte entry per frame,
# then the frames.
python3 - "$out/favicon.ico" "$tmp/icon-16.png" "$tmp/icon-32.png" "$tmp/icon-48.png" <<'PY'
import struct
import sys

target, *frames = sys.argv[1:]
images = []
for path in frames:
    with open(path, "rb") as f:
        data = f.read()
    if data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        sys.exit(f"make-favicons: {path} is not a PNG")
    width, height, depth, color = struct.unpack(">IIBB", data[16:26])
    # Bits per pixel from the PNG's own header (grey, RGB, palette, grey
    # with alpha, RGBA).
    channels = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[color]
    images.append((width, height, depth * channels, data))

offset = 6 + 16 * len(images)
out = bytearray(struct.pack("<HHH", 0, 1, len(images)))
for width, height, bits, data in images:
    # Width and height 0 mean 256; no palette count; one plane.
    out += struct.pack("<BBBBHHII", width % 256, height % 256, 0, 0, 1, bits, len(data), offset)
    offset += len(data)
for _, _, _, data in images:
    out += data
with open(target, "wb") as f:
    f.write(out)
PY

for file in favicon.ico favicon-32x32.png apple-touch-icon.png; do
  printf '%8d B  %s\n' "$(wc -c < "$out/$file")" "crates/board-ui/web/public/$file"
done
