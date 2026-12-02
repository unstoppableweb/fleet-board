// PriorityIcon (docs/design/markers.md), after Linear's (StatusGlyph is in
// ./StatusGlyph). The priority icon
// is three rising bars (high three filled, medium two, low one), a filled
// square with an exclamation mark for urgent, three dashes for none. It is
// an image named in words, for the tooltip and assistive technology.
import { Match, Switch, type JSX } from "solid-js";
import "./glyph.css";

// StatusGlyph is its own module (./StatusGlyph): a value re-export here would pull it
// into the entry chunk, which loads this module for the cards' PriorityIcon.
export type { StatusCategory } from "./StatusGlyph";

export type Priority = "urgent" | "high" | "medium" | "low" | "none";

const PRIORITY_NAME: Record<Priority, string> = { urgent: "Urgent", high: "High", medium: "Medium", low: "Low", none: "No priority" };

export function PriorityIcon(props: { priority: Priority | string; size?: "sm" | "md"; testid?: string }): JSX.Element {
  const level = (): Priority => {
    const p = props.priority;
    return p === "urgent" || p === "high" || p === "medium" || p === "low" ? p : "none";
  };
  const filled = (): number => ({ urgent: 0, high: 3, medium: 2, low: 1, none: 0 })[level()];
  const px = (): number => (props.size === "md" ? 16 : 14);
  return (
    <svg class="ui-priority-icon" data-priority={level()} data-testid={props.testid} width={px()} height={px()} viewBox="0 0 14 14" role="img" aria-label={PRIORITY_NAME[level()]}>
      <title>{PRIORITY_NAME[level()]}</title>
      <Switch
        fallback={
          <>
            <rect x="1.5" y="8" width="2.5" height="4.5" rx="0.75" class={filled() >= 1 ? "ui-priority-on" : "ui-priority-off"} />
            <rect x="5.75" y="5" width="2.5" height="7.5" rx="0.75" class={filled() >= 2 ? "ui-priority-on" : "ui-priority-off"} />
            <rect x="10" y="2" width="2.5" height="10.5" rx="0.75" class={filled() >= 3 ? "ui-priority-on" : "ui-priority-off"} />
          </>
        }
      >
        <Match when={level() === "urgent"}>
          <rect x="1" y="1" width="12" height="12" rx="3" fill="currentColor" />
          <path d="M7 3.75v4M7 10v.25" fill="none" class="ui-glyph-cut" stroke-width="1.75" stroke-linecap="round" />
        </Match>
        <Match when={level() === "none"}>
          <path d="M1.75 7h2.5M5.75 7h2.5M9.75 7h2.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />
        </Match>
      </Switch>
    </svg>
  );
}

export function priorityName(priority: Priority | string): string {
  return PRIORITY_NAME[(priority as Priority) in PRIORITY_NAME ? (priority as Priority) : "none"];
}
