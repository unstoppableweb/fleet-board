// What an attachment image costs to decode, read from its header before the
// browser sees it: a small, highly compressible file can
// claim enough pixels or frames to take gigabytes once decoded. Each reader
// walks the file once, never past its end, and gives up (null) on anything
// it does not recognise, so only a known, checked raster reaches an <img>.
// Framework-agnostic.

/** An image's canvas and how many frames it animates (1 when still). */
export interface ImageInfo {
  width: number;
  height: number;
  frames: number;
}

/** The most pixels one frame may have: 25 MP, about 100 MB decoded (a 12 MP photo, a 4K screenshot fit). */
export const MAX_IMAGE_PIXELS = 25_000_000;
/** The longest side, in pixels (past it, browsers fail or tile anyway). */
export const MAX_IMAGE_SIDE = 16_384;
/** The most pixels an animation may have across all of its frames. */
export const MAX_ANIMATION_PIXELS = 250_000_000;

/** Why an image is not previewed, for the preview's message; null when it is within the budget. */
export function imageBudgetProblem(info: ImageInfo | null): string | null {
  if (info === null) return "It isn't an image the preview can check.";
  const { width, height, frames } = info;
  const size = `${width} × ${height}`;
  if (width < 1 || height < 1) return "It has no pixels.";
  if (width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE || width * height > MAX_IMAGE_PIXELS) return `It is too large to preview (${size} pixels).`;
  if (width * height * frames > MAX_ANIMATION_PIXELS) return `Its animation is too large to preview (${size} pixels, ${frames} frames).`;
  return null;
}

/** The canvas and frame count of a PNG (APNG), GIF, JPEG or WebP, from its bytes; null for anything else. */
export function imageInfo(bytes: Uint8Array): ImageInfo | null {
  if (startsWith(bytes, [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])) return png(bytes);
  if (startsWith(bytes, [0x47, 0x49, 0x46, 0x38]) && (bytes[4] === 0x37 || bytes[4] === 0x39) && bytes[5] === 0x61) return gif(bytes);
  if (startsWith(bytes, [0xff, 0xd8, 0xff])) return jpeg(bytes);
  if (startsWith(bytes, [0x52, 0x49, 0x46, 0x46]) && ascii(bytes, 8, 4) === "WEBP") return webp(bytes);
  return null;
}

function startsWith(bytes: Uint8Array, prefix: readonly number[]): boolean {
  return bytes.length >= prefix.length && prefix.every((b, i) => bytes[i] === b);
}

function ascii(bytes: Uint8Array, at: number, length: number): string {
  if (at + length > bytes.length) return "";
  return String.fromCharCode(...bytes.subarray(at, at + length));
}

// Every multi-byte read checks the bounds itself; out of range is -1, which the readers treat as malformed.
function u16be(b: Uint8Array, at: number): number {
  return at + 2 <= b.length ? ((b[at] as number) << 8) | (b[at + 1] as number) : -1;
}
function u16le(b: Uint8Array, at: number): number {
  return at + 2 <= b.length ? (b[at] as number) | ((b[at + 1] as number) << 8) : -1;
}
function u24le(b: Uint8Array, at: number): number {
  return at + 3 <= b.length ? (b[at] as number) | ((b[at + 1] as number) << 8) | ((b[at + 2] as number) << 16) : -1;
}
function u32be(b: Uint8Array, at: number): number {
  return at + 4 <= b.length ? (b[at] as number) * 0x1000000 + (((b[at + 1] as number) << 16) | ((b[at + 2] as number) << 8) | (b[at + 3] as number)) : -1;
}
function u32le(b: Uint8Array, at: number): number {
  return at + 4 <= b.length ? (b[at + 3] as number) * 0x1000000 + (((b[at + 2] as number) << 16) | ((b[at + 1] as number) << 8) | (b[at] as number)) : -1;
}

/**
 * PNG: IHDR first. An APNG's frame count is the larger of its `acTL` count
 * and the `fcTL` chunks actually in the file (a decoder may play frames past
 * a count that understates them); every chunk is walked, once.
 */
function png(b: Uint8Array): ImageInfo | null {
  if (u32be(b, 8) !== 13 || ascii(b, 12, 4) !== "IHDR") return null;
  const width = u32be(b, 16);
  const height = u32be(b, 20);
  if (width < 0 || height < 0) return null;
  let declared = 1;
  let controls = 0;
  // Chunks: length, type, data, CRC.
  for (let at = 33; at + 8 <= b.length; ) {
    const length = u32be(b, at);
    const type = ascii(b, at + 4, 4);
    if (type === "IEND") break;
    if (type === "acTL") {
      const count = u32be(b, at + 8);
      if (count < 1) return null;
      declared = count;
    } else if (type === "fcTL") controls += 1;
    at += 12 + length;
  }
  return { width, height, frames: Math.max(declared, controls) };
}

/**
 * GIF: the logical screen, grown to hold every frame's whole rectangle
 * (its offset plus its size), as decoders grow the canvas for a frame that
 * sticks out; every image descriptor is walked.
 */
function gif(b: Uint8Array): ImageInfo | null {
  let width = u16le(b, 6);
  let height = u16le(b, 8);
  if (width < 0 || height < 0 || b.length < 13) return null;
  const flags = b[10] as number;
  let at = 13 + (flags & 0x80 ? 3 << ((flags & 7) + 1) : 0);
  let frames = 0;
  // Data sub-blocks: a size byte, then that many bytes, until a zero size.
  const skipBlocks = (from: number): number => {
    let i = from;
    while (i < b.length) {
      const size = b[i] as number;
      i += 1;
      if (size === 0) return i;
      i += size;
    }
    return -1;
  };
  while (at < b.length) {
    const introducer = b[at] as number;
    if (introducer === 0x3b) break;
    if (introducer === 0x21) {
      at = skipBlocks(at + 2);
    } else if (introducer === 0x2c) {
      const left = u16le(b, at + 1);
      const top = u16le(b, at + 3);
      const w = u16le(b, at + 5);
      const h = u16le(b, at + 7);
      if (left < 0 || top < 0 || w < 0 || h < 0 || at + 10 > b.length) break;
      width = Math.max(width, left + w);
      height = Math.max(height, top + h);
      frames += 1;
      const local = b[at + 9] as number;
      // The descriptor (10 bytes), a local colour table, the LZW code size, then the data.
      at = skipBlocks(at + 10 + (local & 0x80 ? 3 << ((local & 7) + 1) : 0) + 1);
    } else {
      // Not a block a GIF holds (padding, say): a decoder might skip it and play
      // frames this walk would not count, so the image is not previewed.
      return null;
    }
    if (at < 0) break;
  }
  // A cut-off file still shows the frames it has (none past the end).
  return frames > 0 ? { width, height, frames } : null;
}

/**
 * Markers a JPEG decoder (libjpeg-turbo, in Chromium and Firefox) reads as a
 * segment with a length: SOFn and DHT/DAC (C0-CF but C8), DQT, DNL, DRI,
 * APPn and COM. Anything else (a stuffed FF 00, a reserved marker) the
 * decoder handles another way, so skipping it by a "length" could land this
 * walk on a decoy frame header the decoder never reads: the image is refused.
 */
function lengthMarker(marker: number): boolean {
  return (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc8) || marker === 0xdb || marker === 0xdc || marker === 0xdd || (marker >= 0xe0 && marker <= 0xef) || marker === 0xfe;
}

/** JPEG: the first start-of-frame marker's dimensions; always one frame. */
function jpeg(b: Uint8Array): ImageInfo | null {
  let at = 2;
  while (at < b.length) {
    if (b[at] !== 0xff) return null;
    while (b[at] === 0xff) at += 1;
    const marker = b[at] as number;
    at += 1;
    // Markers without a length.
    if (marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)) continue;
    // End of image or start of scan before any frame header, or a marker that is no segment: refused.
    if (!lengthMarker(marker)) return null;
    const length = u16be(b, at);
    if (length < 2) return null;
    if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
      const height = u16be(b, at + 3);
      const width = u16be(b, at + 5);
      return width < 0 || height < 0 ? null : { width, height, frames: 1 };
    }
    at += length;
  }
  return null;
}

/** WebP: the simple (VP8, VP8L) or extended (VP8X) header; an animation's ANMF chunks are counted. */
function webp(b: Uint8Array): ImageInfo | null {
  const kind = ascii(b, 12, 4);
  if (kind === "VP8 ") {
    if (b[23] !== 0x9d || b[24] !== 0x01 || b[25] !== 0x2a) return null;
    const width = u16le(b, 26);
    const height = u16le(b, 28);
    return width < 0 || height < 0 ? null : { width: width & 0x3fff, height: height & 0x3fff, frames: 1 };
  }
  if (kind === "VP8L") {
    if (b[20] !== 0x2f) return null;
    const bits = u32le(b, 21);
    if (bits < 0) return null;
    return { width: (bits & 0x3fff) + 1, height: (Math.floor(bits / 0x4000) & 0x3fff) + 1, frames: 1 };
  }
  if (kind !== "VP8X") return null;
  const width = u24le(b, 24);
  const height = u24le(b, 27);
  if (width < 0 || height < 0) return null;
  let frames = 1;
  if ((b[20] as number) & 0x02) {
    // Animated: count the frame chunks. Chunks: fourcc, little-endian size, data padded to even.
    frames = 0;
    for (let at = 12; at + 8 <= b.length; ) {
      const size = u32le(b, at + 4);
      if (ascii(b, at, 4) === "ANMF") frames += 1;
      at += 8 + size + (size & 1);
    }
    if (frames === 0) return null;
  }
  return { width: width + 1, height: height + 1, frames };
}
