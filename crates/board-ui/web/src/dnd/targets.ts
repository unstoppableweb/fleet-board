export const CARD_CONTROL = "a, button, input, textarea, select";
export const MOUSE_SLOP = 4;
export const TOUCH_SLOP = 8;
export const TOUCH_HOLD_MS = 250;
export const isTouch = (event: PointerEvent): boolean => event.pointerType === "touch";
