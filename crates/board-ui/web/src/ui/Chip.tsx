// Chip (docs/design/markers.md): a token the user acts on (a label, a
// property, a filter, a PR ref). `onClick` makes it an action; `onRemove`
// adds a remove button named `Remove <label>`. A segmented chip is
// Linear's filter chip, `Status | is | In Progress | ×`: each segment is its
// own button (the property opens the property list, the operator toggles,
// the value opens the value picker), and × removes it. A long value
// truncates; its full text is the native title (plain text cut off).
import { For, Show, type JSX } from "solid-js";
import { CloseIcon } from "./icons";
import "./chip.css";

export interface ChipProps {
  children: JSX.Element;
  /** The text for `Remove <label>` and the title (the chip's own text). */
  label: string;
  icon?: () => JSX.Element;
  onClick?: () => void;
  onRemove?: () => void;
  testid?: string;
}

export function Chip(props: ChipProps): JSX.Element {
  return (
    <span class="ui-chip" data-testid={props.testid}>
      <Show
        when={props.onClick}
        fallback={
          <span class="ui-chip-body" title={props.label}>
            <Show when={props.icon}>{(icon) => icon()()}</Show>
            <span class="ui-chip-text">{props.children}</span>
          </span>
        }
      >
        {(onClick) => (
          <button type="button" class="ui-chip-body" title={props.label} onClick={() => onClick()()}>
            <Show when={props.icon}>{(icon) => icon()()}</Show>
            <span class="ui-chip-text">{props.children}</span>
          </button>
        )}
      </Show>
      <Show when={props.onRemove}>
        {(onRemove) => (
          <button type="button" class="ui-chip-remove" aria-label={`Remove ${props.label}`} onClick={() => onRemove()()}>
            <CloseIcon />
          </button>
        )}
      </Show>
    </span>
  );
}

export interface ChipSegment {
  /** `property` and `operator` take the secondary ink, `value` the primary one. */
  kind: "property" | "operator" | "value";
  text: string;
  onClick?: () => void;
  icon?: () => JSX.Element;
}

export function SegmentedChip(props: { segments: readonly ChipSegment[]; label: string; onRemove?: () => void; testid?: string }): JSX.Element {
  return (
    <span class="ui-chip ui-chip-segmented" role="group" aria-label={props.label} data-testid={props.testid}>
      <For each={props.segments}>
        {(segment) => (
          // A segment you can't act on (a fixed operator) is text, not a disabled button.
          <Show
            when={segment.onClick}
            fallback={
              <span class="ui-chip-segment" data-kind={segment.kind} data-static="true" title={segment.text}>
                <Show when={segment.icon}>{(icon) => icon()()}</Show>
                <span class="ui-chip-text">{segment.text}</span>
              </span>
            }
          >
            {(onClick) => (
              <button type="button" class="ui-chip-segment" data-kind={segment.kind} title={segment.text} onClick={() => onClick()()}>
                <Show when={segment.icon}>{(icon) => icon()()}</Show>
                <span class="ui-chip-text">{segment.text}</span>
              </button>
            )}
          </Show>
        )}
      </For>
      <Show when={props.onRemove}>
        {(onRemove) => (
          <button type="button" class="ui-chip-segment ui-chip-remove" aria-label={`Remove ${props.label}`} onClick={() => onRemove()()}>
            <CloseIcon />
          </button>
        )}
      </Show>
    </span>
  );
}
