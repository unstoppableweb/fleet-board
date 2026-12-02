// The push-reach mark's choice and words, plain text and
// unit-testable without a DOM. The words hold the summary's typed fields only:
// its state and its last delivery, never a name or a channel's detail
// (skills/board-cli/references/json.md, "Delivery summary").
import type { DeliveryReach } from "./api/types";
import { ago } from "./time";

/** The mark a summary shows: none for no channel, an inactive agent, an unknown state or no summary. */
export type DeliveryMarkKind = "reachable" | "failing";

export function deliveryMark(delivery: DeliveryReach | undefined): DeliveryMarkKind | null {
  switch (delivery?.state) {
    case "ok":
    case "retrying":
      return "reachable";
    case "degraded":
      return "failing";
    default:
      return null;
  }
}

/** "Push reachable · last delivered 5m ago", "Push failing · last delivery failed 2h ago"; undefined with no mark. */
export function deliveryText(delivery: DeliveryReach | undefined, now: number): string | undefined {
  const mark = deliveryMark(delivery);
  if (delivery === undefined || mark === null) return undefined;
  const parts = [mark === "reachable" ? "Push reachable" : "Push failing"];
  if (delivery.state === "retrying") parts.push("retrying");
  const last = delivery.last;
  if (last !== undefined && Number.isFinite(last.at)) {
    if (last.result === "delivered") parts.push(`last delivered ${ago(last.at, now)}`);
    else if (last.result === "failed") parts.push(`last delivery failed ${ago(last.at, now)}`);
  }
  return parts.join(" · ");
}
