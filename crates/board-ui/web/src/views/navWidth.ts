export const WIDTH_KEY = "board.nav.width.v1";

export function navWidth(value: unknown, viewport: number): number {
  const preferred = typeof value === "number" && Number.isFinite(value) ? Math.round(value) : 240;
  return Math.max(200, Math.min(preferred, 360, viewport - 600));
}
