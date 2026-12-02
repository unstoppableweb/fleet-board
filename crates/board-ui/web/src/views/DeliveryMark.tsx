// The push-reach mark: a quiet bell when new messages reach
// the agent by push (`ok`, `retrying`), a warning triangle when its push is
// failing (`degraded`), and nothing otherwise (no channel, inactive, an
// unknown state, or no `delivery` at all, which means unknown, never
// unreachable). Its words are the title and the accessible name.
//
// Only lazy chunks import this module (the Members panel, the board
// settings member list and the plain fields' `@` list statically; the rich comment input with a dynamic
// `import()` on its first `@` or chip), so it and its stylesheet stay out of
// the first load and out of a task open (docs/agents/web.md, "Bundle budget").
import { Show, type JSX } from "solid-js";
import type { DeliveryReach } from "../api/types";
import { deliveryMark, deliveryText, type DeliveryMarkKind } from "../deliveryText";
import { WarningIcon } from "../ui/icons";
import { minuteNow } from "./clock";
import "../styles/delivery.css";

export { deliveryMark, deliveryText, type DeliveryMarkKind };

/** The bell: messages reach this agent by push. 16 × 16, drawn in `currentColor` (docs/design/icons.md). */
const BellIcon = (): JSX.Element => (
  <svg class="ui-icon" width={16} height={16} viewBox="0 0 16 16" aria-hidden="true">
    <path d="M4.25 11.25V7.5a3.75 3.75 0 017.5 0v3.75l1.25 1.25H3zM6.5 14h3" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" />
  </svg>
);

const glyph = (kind: DeliveryMarkKind): JSX.Element => (kind === "failing" ? <WarningIcon /> : <BellIcon />);

/** The mark with its words as the title and the accessible name; nothing without a mark. Tracks the minute clock. */
export function DeliveryMark(props: { delivery: DeliveryReach | undefined }): JSX.Element {
  const text = (): string => deliveryText(props.delivery, minuteNow()) ?? "";
  return (
    <Show when={deliveryMark(props.delivery)} keyed>
      {(kind) => (
        <span class="delivery-mark" data-testid="delivery-mark" data-mark={kind} role="img" aria-label={text()} title={text()}>
          {glyph(kind)}
        </span>
      )}
    </Show>
  );
}

/**
 * The mark as a plain element, for the rich input's chips (built outside
 * Solid's tree). Hidden from assistive technology: the chip's description
 * carries the words.
 */
export function deliveryMarkElement(kind: DeliveryMarkKind): HTMLElement {
  return (
    <span class="delivery-mark" data-testid="delivery-mark" data-mark={kind} aria-hidden="true">
      {glyph(kind)}
    </span>
  ) as HTMLElement;
}
