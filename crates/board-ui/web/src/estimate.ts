// Estimates: a board's scale and an estimate's
// label, as the daemon defines them (board-core `EstimateScale`). The number
// means the same on every board; the scale gives its label and which values
// a write may set. A value off the scale (a scale change keeps it) shows its
// points.
import type { EstimateScale } from "./api/types";

const POINTS: Record<EstimateScale, readonly number[]> = {
  off: [],
  unknown: [],
  exponential: [1, 2, 4, 8, 16],
  fibonacci: [1, 2, 3, 5, 8],
  tshirt: [1, 2, 3, 5, 8],
  linear: [1, 2, 3, 4, 5],
};
const SIZES: Record<number, string> = { 1: "XS", 2: "S", 3: "M", 5: "L", 8: "XL" };

/** The board's scale; absent (an older daemon) or unknown is `off`. */
export function scaleOf(scale: EstimateScale | undefined): EstimateScale {
  return scale !== undefined && scale in POINTS ? scale : "off";
}

/** Whether estimates are on. */
export function estimatesOn(scale: EstimateScale | undefined): boolean {
  return POINTS[scaleOf(scale)].length > 0;
}

/** The points a write may set on the scale, in order. */
export function scalePoints(scale: EstimateScale | undefined): readonly number[] {
  return POINTS[scaleOf(scale)];
}

/** An estimate's label: a T-shirt size on that scale, else its points. */
export function estimateLabel(scale: EstimateScale | undefined, points: number): string {
  return scaleOf(scale) === "tshirt" ? (SIZES[points] ?? String(points)) : String(points);
}
