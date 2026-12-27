// Button and IconButton (docs/design/buttons.md): every action. The
// variants are the approved list (2026-11-13); nothing else exists. A
// labelled button shows its shortcut after the label, read from the
// shortcut registry; an icon-only button is named by `label` (its
// `aria-label`) and gets a Tooltip with the shortcut. Busy keeps the width
// and sets `aria-disabled`.
import { Show, type JSX } from "solid-js";
import { isApple, keyLabel, shortcutKey } from "./shortcuts";
import { Tooltip } from "./Tooltip";
import "./button.css";

export type ButtonVariant = "secondary" | "primary" | "destructive" | "ghost-destructive" | "ghost" | "link";

interface Common {
  variant?: ButtonVariant;
  size?: "sm" | "md";
  disabled?: boolean;
  /** A write in flight: shown by the label the caller passes (Saving…), `aria-disabled`, no clicks. */
  busy?: boolean;
  /** A shortcut id or key, shown after the label (or in the icon button's tooltip). */
  shortcut?: string;
  type?: "button" | "submit";
  onClick?: (e: MouseEvent) => void;
  ref?: (el: HTMLButtonElement) => void;
  /** Placement only (DESIGN.md: a class places, never restyles). */
  class?: string;
  testid?: string;
  id?: string;
  "aria-expanded"?: boolean;
  "aria-controls"?: string;
  "aria-haspopup"?: "menu" | "listbox" | "dialog";
}

export interface ButtonProps extends Common {
  /** A fuller accessible name than the visible label (several "Attach" buttons, "Edit field <key>"). */
  "aria-label"?: string;
  children: JSX.Element;
}

export function Button(props: ButtonProps): JSX.Element {
  return (
    <button
      ref={props.ref}
      id={props.id}
      type={props.type ?? "button"}
      class={props.class ? `ui-button ${props.class}` : "ui-button"}
      data-variant={props.variant ?? "secondary"}
      data-size={props.size ?? "md"}
      data-testid={props.testid}
      disabled={props.disabled}
      aria-label={props["aria-label"]}
      aria-keyshortcuts={props.shortcut && shortcutKey(props.shortcut).replace("Mod+", isApple() ? "Meta+" : "Control+")}
      aria-disabled={props.busy === true ? true : undefined}
      aria-expanded={props["aria-expanded"]}
      aria-controls={props["aria-controls"]}
      aria-haspopup={props["aria-haspopup"]}
      onClick={(e) => {
        // Busy: no second write. aria-disabled alone would let a submit button submit again.
        if (props.busy === true) {
          e.preventDefault();
          return;
        }
        props.onClick?.(e);
      }}
    >
      {props.children}
      <Show when={props.shortcut}>{(key) => <kbd class="ui-button-shortcut">{keyLabel(shortcutKey(key()))}</kbd>}</Show>
    </button>
  );
}

export interface IconButtonProps extends Common {
  "aria-pressed"?: boolean;
  "aria-keyshortcuts"?: string;
  /** The action's name: the accessible name and the tooltip (Close, More actions). */
  label: string;
  icon: () => JSX.Element;
  dismissFromPage?: (event: KeyboardEvent, anchor: HTMLElement | undefined) => boolean;
}

export function IconButton(props: IconButtonProps): JSX.Element {
  return (
    <Tooltip label={props.label} shortcut={props.shortcut} dismissFromPage={props.dismissFromPage}>
      <button
        ref={props.ref}
        id={props.id}
        type={props.type ?? "button"}
        class={props.class ? `ui-button ui-icon-button ${props.class}` : "ui-button ui-icon-button"}
        data-variant={props.variant ?? "ghost"}
        data-size={props.size ?? "md"}
        data-testid={props.testid}
        disabled={props.disabled}
        aria-label={props.label}
        aria-pressed={props["aria-pressed"]}
        aria-keyshortcuts={props["aria-keyshortcuts"]}
        aria-disabled={props.busy === true ? true : undefined}
        aria-expanded={props["aria-expanded"]}
        aria-controls={props["aria-controls"]}
        aria-haspopup={props["aria-haspopup"]}
        onClick={(e) => {
          // Busy: no second write. aria-disabled alone would let a submit button submit again.
          if (props.busy === true) {
            e.preventDefault();
            return;
          }
          props.onClick?.(e);
        }}
      >
        {props.icon()}
      </button>
    </Tooltip>
  );
}
