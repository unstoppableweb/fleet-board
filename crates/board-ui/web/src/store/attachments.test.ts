import { describe, expect, it } from "vitest";
import { imageBudgetProblem, imageInfo, MAX_ANIMATION_PIXELS, MAX_IMAGE_PIXELS, MAX_IMAGE_SIDE } from "./imageInfo";
import { PRETTY_JSON_DEPTH, PRETTY_JSON_MAX, prettyJson } from "./attachmentPreview";
import { previewKind } from "./attachments";

describe("the attachment preview never renders active content", () => {
  it("offers SVG, HTML and other types as a download, never inline", () => {
    for (const type of ["image/svg+xml", "text/html", "application/xhtml+xml", "application/octet-stream"]) expect(previewKind(type)).toBe("none");
  });
});

describe("pretty-printed JSON stays bounded", () => {
  it("pretty-prints a whole small file and leaves a cut-off head or non-JSON as it is", () => {
    expect(prettyJson('{"a":1,"b":[1,2]}', true)).toBe('{\n  "a": 1,\n  "b": [\n    1,\n    2\n  ]\n}');
    expect(prettyJson('{"a":1,"b":[1,2]}', false)).toBe('{"a":1,"b":[1,2]}');
    expect(prettyJson("{ not json", true)).toBe("{ not json");
    // The bounded printer matches JSON.stringify exactly, including the corners.
    const long = "é😀\u0001\"\\".repeat(3000);
    for (const value of [[], {}, [[], {}, [{}]], { __proto__x: 1, "": null, a: [true, false, -0, 1.5e-7, 1e21] }, { s: long, [long]: "k" }, "plain", 0]) {
      const source = JSON.stringify(value);
      expect(prettyJson(source, true)).toBe(JSON.stringify(JSON.parse(source), null, 2));
    }
    expect(prettyJson('{"__proto__":{"x":1}}', true)).toBe('{\n  "__proto__": {\n    "x": 1\n  }\n}');
  });

  it("shows a deeply nested or expanding file as it is, without building the expansion", () => {
    const deep = "[".repeat(PRETTY_JSON_DEPTH + 1) + "]".repeat(PRETTY_JSON_DEPTH + 1);
    expect(prettyJson(deep, true)).toBe(deep);
    // Review run 3 of PR 75: about 250 KB that pretty-printed to about 261 MB.
    const bomb = "[".repeat(60) + "[],".repeat(80_000) + "[]" + "]".repeat(60);
    const start = performance.now();
    expect(prettyJson(bomb, true)).toBe(bomb);
    expect(performance.now() - start).toBeLessThan(500);
    // Numbers that print longer than they are written (the gate on PR 75, Codex 4): 1e20 prints 21 digits.
    const exponents = `[${Array.from({ length: 50_000 }, () => "1e20").join(",")}]`;
    const pretty = prettyJson(exponents, true);
    expect(pretty.length).toBeLessThanOrEqual(PRETTY_JSON_MAX);
    expect(pretty).toBe(exponents);
    // Brackets inside strings don't count as nesting.
    const strings = JSON.stringify({ s: "[".repeat(200) });
    expect(prettyJson(strings, true).length).toBeLessThan(PRETTY_JSON_MAX);
    expect(prettyJson(strings, true)).toContain('\n  "s": ');
  });
});

describe("image decode budget", () => {
  const be32 = (n: number): number[] => [(n >>> 24) & 255, (n >>> 16) & 255, (n >>> 8) & 255, n & 255];
  const le16 = (n: number): number[] => [n & 255, (n >>> 8) & 255];
  const le24 = (n: number): number[] => [n & 255, (n >>> 8) & 255, (n >>> 16) & 255];
  const le32 = (n: number): number[] => [...le16(n & 0xffff), ...le16(n >>> 16)];
  const chars = (s: string): number[] => [...s].map((c) => c.charCodeAt(0));
  const pngChunk = (type: string, data: number[]): number[] => [...be32(data.length), ...chars(type), ...data, 0, 0, 0, 0];
  const png = (w: number, h: number, frames?: number): Uint8Array =>
    Uint8Array.from([
      0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
      ...pngChunk("IHDR", [...be32(w), ...be32(h), 8, 6, 0, 0, 0]),
      ...pngChunk("tEXt", chars("a\0b")),
      ...(frames === undefined ? [] : pngChunk("acTL", [...be32(frames), ...be32(0)])),
      ...pngChunk("IDAT", [1, 2, 3]),
      ...pngChunk("IEND", []),
    ]);
  const gif = (w: number, h: number, frames: number, frameSide = 1, offset = 0, tail: number[] = [0x3b]): Uint8Array => {
    const frame = [0x21, 0xf9, 4, 0, 0, 0, 0, 0, 0x2c, ...le16(offset), ...le16(offset), ...le16(frameSide), ...le16(frameSide), 0, 2, 2, 0x4c, 0x01, 0];
    return Uint8Array.from([...chars("GIF89a"), ...le16(w), ...le16(h), 0x80, 0, 0, 0, 0, 0, 255, 255, 255, ...Array.from({ length: frames }, () => frame).flat(), ...tail]);
  };
  const jpeg = (w: number, h: number, sof = 0xc0): Uint8Array =>
    Uint8Array.from([0xff, 0xd8, 0xff, 0xe0, 0, 16, ...chars("JFIF\0"), 1, 1, 0, 0, 1, 0, 1, 0, 0, 0xff, 0xc4, 0, 3, 0, 0xff, sof, 0, 11, 8, ...be32((h << 16) | w).slice(0, 2), ...be32(w).slice(2), 1, 1, 0x11, 0, 0xff, 0xda, 0, 2, 0xff, 0xd9]);
  const riff = (body: number[]): Uint8Array => Uint8Array.from([...chars("RIFF"), ...le32(body.length + 4), ...chars("WEBP"), ...body]);
  const webpLossy = (w: number, h: number): Uint8Array => riff([...chars("VP8 "), ...le32(10), 0, 0, 0, 0x9d, 0x01, 0x2a, ...le16(w), ...le16(h)]);
  const webpLossless = (w: number, h: number): Uint8Array => riff([...chars("VP8L"), ...le32(5), 0x2f, ...le32((w - 1) | ((h - 1) * 0x4000))]);
  const webpExtended = (w: number, h: number, frames?: number): Uint8Array =>
    riff([
      ...chars("VP8X"), ...le32(10), frames === undefined ? 0 : 0x02, 0, 0, 0, ...le24(w - 1), ...le24(h - 1),
      ...(frames === undefined ? [] : [...chars("ANIM"), ...le32(6), 0, 0, 0, 0, 0, 0, ...Array.from({ length: frames }, () => [...chars("ANMF"), ...le32(3), 1, 2, 3, 0]).flat()]),
    ]);

  it("reads the canvas and frame count of every previewed format", () => {
    expect(imageInfo(png(640, 480))).toEqual({ width: 640, height: 480, frames: 1 });
    expect(imageInfo(png(100, 50, 12))).toEqual({ width: 100, height: 50, frames: 12 });
    expect(imageInfo(gif(320, 200, 3))).toEqual({ width: 320, height: 200, frames: 3 });
    expect(imageInfo(jpeg(1024, 768))).toEqual({ width: 1024, height: 768, frames: 1 });
    expect(imageInfo(jpeg(1024, 768, 0xc2))).toEqual({ width: 1024, height: 768, frames: 1 });
    expect(imageInfo(webpLossy(300, 200))).toEqual({ width: 300, height: 200, frames: 1 });
    expect(imageInfo(webpLossless(300, 200))).toEqual({ width: 300, height: 200, frames: 1 });
    expect(imageInfo(webpExtended(4000, 3000))).toEqual({ width: 4000, height: 3000, frames: 1 });
    expect(imageInfo(webpExtended(64, 64, 7))).toEqual({ width: 64, height: 64, frames: 7 });
    // A GIF frame larger than its screen counts at its own size.
    expect(imageInfo(gif(1, 1, 1, 9000))).toEqual({ width: 9000, height: 9000, frames: 1 });
  });

  it("previews ordinary images and refuses ones that decode too large", () => {
    expect(imageBudgetProblem(imageInfo(png(4000, 3000)))).toBeNull();
    expect(imageBudgetProblem(imageInfo(jpeg(3840, 2160)))).toBeNull();
    expect(imageBudgetProblem(imageInfo(gif(480, 270, 300)))).toBeNull();
    expect(imageBudgetProblem(imageInfo(png(20_000, 20_000)))).toContain("20000 × 20000");
    expect(imageBudgetProblem(imageInfo(png(MAX_IMAGE_SIDE + 1, 1)))).toContain("too large");
    expect(imageBudgetProblem(imageInfo(png(5001, 5000)))).toContain("too large");
    expect(imageBudgetProblem(imageInfo(png(1000, 1000, 251)))).toContain("251 frames");
    expect(imageBudgetProblem(imageInfo(webpExtended(16_000, 16_000)))).toContain("too large");
    expect(imageBudgetProblem(imageInfo(gif(1, 1, 1, 60_000)))).toContain("too large");
    expect(imageBudgetProblem(imageInfo(png(0, 10)))).toContain("no pixels");
    // The passing side of every edge (review run 1 of PR 79): exactly at a limit is allowed.
    expect(5000 * 5000).toBe(MAX_IMAGE_PIXELS);
    expect(imageBudgetProblem(imageInfo(png(5000, 5000)))).toBeNull();
    expect(imageBudgetProblem(imageInfo(png(MAX_IMAGE_SIDE, 1)))).toBeNull();
    expect(imageBudgetProblem(imageInfo(png(1, MAX_IMAGE_SIDE)))).toBeNull();
    expect(1000 * 1000 * 250).toBe(MAX_ANIMATION_PIXELS);
    expect(imageBudgetProblem(imageInfo(png(1000, 1000, 250)))).toBeNull();
  });

  it("sizes an image as the browser's decoder does, so no header hides a larger one (review run 1 of PR 79)", () => {
    // A GIF frame placed far outside a 1x1 screen grows the decoder's canvas to hold it.
    expect(imageInfo(gif(1, 1, 1, 1, 20_000))).toEqual({ width: 20_001, height: 20_001, frames: 1 });
    expect(imageBudgetProblem(imageInfo(gif(1, 1, 1, 1, 20_000)))).toContain("too large");
    // A byte a GIF never holds between blocks (padding): a decoder may skip it and play
    // more frames, so the image is refused rather than counted short.
    expect(imageInfo(gif(1000, 1000, 1, 1000, 0, [0x00, 0x2c]))).toBeNull();
    // JPEG: a stuffed FF 00 is no segment. Skipping it by a "length" (0x0019) would land on a
    // decoy 1x1 frame header padded into a later APP1, while the decoder reads the real
    // 20000x20000 one right after the FF 00.
    const sof = (w: number, h: number): number[] => [0xff, 0xc0, 0, 11, 8, (h >> 8) & 255, h & 255, (w >> 8) & 255, w & 255, 1, 1, 0x11, 0];
    const decoy = Uint8Array.from([0xff, 0xd8, 0xff, 0x00, 0x00, 0x19, ...sof(20_000, 20_000), 0xff, 0xe1, 0, 21, 0, 0, 0, 0, 0, 0, ...sof(1, 1), 0xff, 0xd9]);
    expect(imageInfo(decoy)).toBeNull();
    // Reserved markers too.
    expect(imageInfo(Uint8Array.from([0xff, 0xd8, 0xff, 0xf0, 0, 4, 0, 0, ...sof(10, 10)]))).toBeNull();
    // APNG: an acTL that understates the fcTL frames in the file counts the frames.
    const fctl = pngChunk("fcTL", Array.from({ length: 26 }, () => 0));
    const apng = png(1000, 1000, 1);
    const many = Uint8Array.from([...apng.subarray(0, apng.length - 12), ...Array.from({ length: 300 }, () => fctl).flat(), ...apng.subarray(apng.length - 12)]);
    expect(imageInfo(many)?.frames).toBe(300);
    expect(imageBudgetProblem(imageInfo(many))).toContain("300 frames");
  });

  it("refuses what it cannot read, and never throws on cut-off or random bytes", () => {
    const svg = new TextEncoder().encode('<svg xmlns="http://www.w3.org/2000/svg"/>');
    expect(imageBudgetProblem(imageInfo(svg))).not.toBeNull();
    expect(imageInfo(new Uint8Array())).toBeNull();
    const samples = [png(10, 10, 3), gif(10, 10, 2), jpeg(10, 10), webpLossy(10, 10), webpLossless(10, 10), webpExtended(10, 10, 2)];
    for (const sample of samples) {
      for (let cut = 0; cut < sample.length; cut += 1) {
        const info = imageInfo(sample.subarray(0, cut));
        // A cut-off header is null, or an image no bigger than the whole file's.
        if (info !== null) expect(info.width * info.height).toBeLessThanOrEqual(100);
      }
    }
    let seed = 7;
    const random = (): number => (seed = (seed * 1103515245 + 12345) % 2 ** 31) % 256;
    for (let i = 0; i < 2000; i += 1) {
      const head = samples[i % samples.length] as Uint8Array;
      // The first 24 bytes kept (signature and first chunk header), so the chunk walkers run on random data.
      const bytes = Uint8Array.from({ length: 96 }, (_, j) => (j < 24 && j < head.length ? (head[j] as number) : random()));
      expect(() => imageInfo(bytes)).not.toThrow();
      // And whole samples with a few bytes changed anywhere.
      const mutated = Uint8Array.from(head);
      for (let k = 0; k < 3; k += 1) mutated[random() % mutated.length] = random();
      const info = imageInfo(mutated);
      if (info !== null) expect(Number.isFinite(info.width * info.height * info.frames)).toBe(true);
    }
    // A chunk length pointing far past the end (or wrapping) stops the walk.
    const bad = png(10, 10);
    bad.set(be32(0xffffffff), 33);
    expect(imageInfo(bad)).toEqual({ width: 10, height: 10, frames: 1 });
  });
});
