// Overlay placement (docs/design/overlays.md: the primitive owns placement
// and collision with the viewport). Pure geometry, unit-testable: where a
// box of a given size goes beside an anchor rectangle or a point, flipped
// to the other side when it does not fit, then clamped into the viewport.

export interface Rect {
  top: number;
  left: number;
  width: number;
  height: number;
}

export type Placement = "bottom-start" | "bottom-end" | "top-start" | "right-start" | "bottom-center";

export interface Placed {
  top: number;
  left: number;
  /** The side it ended on, for styling (`bottom`, `top`, `right`, `left`). */
  side: "bottom" | "top" | "right" | "left";
}

/** The gap between an anchor and its overlay, and the margin kept from the viewport's edges. */
export const GAP = 4;
export const MARGIN = 8;

/** Where a `size` box goes for an anchor `rect` in a `viewport` (width, height). */
export function place(rect: Rect, size: { width: number; height: number }, viewport: { width: number; height: number }, placement: Placement = "bottom-start"): Placed {
  const clampX = (x: number): number => Math.max(MARGIN, Math.min(x, viewport.width - MARGIN - size.width));
  const clampY = (y: number): number => Math.max(MARGIN, Math.min(y, viewport.height - MARGIN - size.height));
  if (placement === "right-start") {
    const right = rect.left + rect.width + GAP;
    const fitsRight = right + size.width <= viewport.width - MARGIN;
    const left = fitsRight ? right : rect.left - GAP - size.width;
    return { top: clampY(rect.top), left: clampX(left), side: fitsRight || left < MARGIN ? "right" : "left" };
  }
  const below = rect.top + rect.height + GAP;
  const above = rect.top - GAP - size.height;
  const fitsBelow = below + size.height <= viewport.height - MARGIN;
  const fitsAbove = above >= MARGIN;
  // Prefer the asked side; flip only when the other side fits and this one does not.
  const wantTop = placement === "top-start";
  const top = wantTop ? (fitsAbove || !fitsBelow ? above : below) : fitsBelow || !fitsAbove ? below : above;
  const side: Placed["side"] = top === above ? "top" : "bottom";
  const x = placement === "bottom-end" ? rect.left + rect.width - size.width : placement === "bottom-center" ? rect.left + rect.width / 2 - size.width / 2 : rect.left;
  return { top: clampY(top), left: clampX(x), side };
}

/** A point (a right-click) as a zero-size anchor. */
export function pointRect(x: number, y: number): Rect {
  return { top: y, left: x, width: 0, height: 0 };
}
