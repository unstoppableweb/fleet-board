// Badge, Count and Dot (docs/design/markers.md): small markers from one
// vocabulary. A Badge is a word (a state, a role); a Count a number, plain
// beside a label or a capped capsule on an icon; a Dot a meaning with no
// text (named by `label` when it stands alone).
import { Show, type JSX } from "solid-js";
import "./field.css";
import "./marker.css";

export type Tone = "neutral" | "info" | "success" | "warning" | "danger" | "special";

export function Badge(props: { tone?: Tone; children: JSX.Element; testid?: string }): JSX.Element {
  return (
    <span class="ui-badge" data-tone={props.tone ?? "neutral"} data-testid={props.testid}>
      {props.children}
    </span>
  );
}

/** A number: `plain` beside a label, or a `capsule` on an icon, capped (`99+`). `partial` adds `+` (a known lower bound). */
export function Count(props: { value: number; variant?: "plain" | "capsule"; tone?: "neutral" | "info"; max?: number; partial?: boolean; label?: string; testid?: string }): JSX.Element {
  const text = (): string => {
    const max = props.max ?? 99;
    if (props.variant === "capsule" && props.value > max) return `${max}+`;
    return props.partial === true ? `${props.value}+` : String(props.value);
  };
  // A label ("128 unread") is read in place of the digits: a generic span can't carry an
  // aria-label, so the digits are hidden from assistive tech and the label is hidden text.
  return (
    <span class="ui-count" data-variant={props.variant ?? "plain"} data-tone={props.tone ?? "neutral"} data-testid={props.testid}>
      <Show when={props.label} fallback={text()}>
        {(label) => (
          <>
            <span aria-hidden="true">{text()}</span>
            <span class="ui-visually-hidden">{label()}</span>
          </>
        )}
      </Show>
    </span>
  );
}

export function Dot(props: { tone?: "neutral" | "info" | "danger"; label?: string; testid?: string }): JSX.Element {
  return (
    <Show when={props.label} fallback={<span class="ui-dot" data-tone={props.tone ?? "neutral"} aria-hidden="true" data-testid={props.testid} />}>
      {(label) => <span class="ui-dot" data-tone={props.tone ?? "neutral"} role="img" aria-label={label()} data-testid={props.testid} />}
    </Show>
  );
}
