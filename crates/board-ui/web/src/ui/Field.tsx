// TextField and TextArea (docs/design/forms.md): a visible label wired to
// the control, help under it in --fg-tertiary, the error (when there is
// one) first under it, and the destructive edge on `aria-invalid`. Fields
// are rounded rectangles: sm 28 px (panels, toolbars, settings rows) or md
// 36 px (a dialog form). A text area submits its form with Ctrl/⌘ Enter.
import { Show, type JSX } from "solid-js";
import { uid } from "./ids";
import { isApple } from "./shortcuts";
import "./field.css";
import "./form-field.css";

interface FieldCommon {
  label: string;
  /** The label is visually hidden (a toolbar search); it still names the control. */
  hideLabel?: boolean;
  value: string;
  onInput: (value: string) => void;
  help?: string;
  error?: string;
  placeholder?: string;
  disabled?: boolean;
  readOnly?: boolean;
  size?: "sm" | "md";
  maxLength?: number;
  testid?: string;
  ref?: (el: HTMLInputElement | HTMLTextAreaElement) => void;
}

function Wrap(p: { id: string; label: string; hideLabel?: boolean; help?: string; error?: string; children: JSX.Element }): JSX.Element {
  return (
    <div class="ui-field">
      <label class="ui-field-label" classList={{ "ui-visually-hidden": p.hideLabel === true }} for={p.id}>
        {p.label}
      </label>
      {p.children}
      <Show when={p.error}>
        <p class="ui-field-error" id={`${p.id}-error`}>
          {p.error}
        </p>
      </Show>
      <Show when={p.help}>
        <p class="ui-field-help" id={`${p.id}-help`}>
          {p.help}
        </p>
      </Show>
    </div>
  );
}

const describedBy = (id: string, p: FieldCommon): string | undefined => [p.error ? `${id}-error` : "", p.help ? `${id}-help` : ""].filter(Boolean).join(" ") || undefined;

export function TextField(props: FieldCommon & { type?: "text" | "search" | "url" | "email"; onEnter?: () => void }): JSX.Element {
  const id = uid("field");
  return (
    <Wrap id={id} label={props.label} hideLabel={props.hideLabel} help={props.help} error={props.error}>
      <input
        ref={props.ref}
        id={id}
        class="ui-input"
        data-size={props.size ?? "sm"}
        data-testid={props.testid}
        type={props.type ?? "text"}
        value={props.value}
        placeholder={props.placeholder}
        disabled={props.disabled}
        readOnly={props.readOnly}
        maxLength={props.maxLength}
        aria-invalid={props.error ? true : undefined}
        aria-describedby={describedBy(id, props)}
        onInput={(e) => props.onInput(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.isComposing && props.onEnter) {
            e.preventDefault();
            props.onEnter();
          }
        }}
      />
    </Wrap>
  );
}

export function TextArea(props: FieldCommon & { rows?: number; onSubmit?: () => void }): JSX.Element {
  const id = uid("field");
  return (
    <Wrap id={id} label={props.label} hideLabel={props.hideLabel} help={props.help} error={props.error}>
      <textarea
        ref={props.ref}
        id={id}
        class="ui-input ui-textarea"
        data-size={props.size ?? "md"}
        data-testid={props.testid}
        rows={props.rows ?? 3}
        value={props.value}
        placeholder={props.placeholder}
        disabled={props.disabled}
        readOnly={props.readOnly}
        maxLength={props.maxLength}
        aria-invalid={props.error ? true : undefined}
        aria-describedby={describedBy(id, props)}
        aria-keyshortcuts={props.onSubmit ? (isApple() ? "Meta+Enter" : "Control+Enter") : undefined}
        onInput={(e) => props.onInput(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && (e.metaKey || e.ctrlKey) && !e.isComposing && e.keyCode !== 229 && props.onSubmit) {
            e.preventDefault();
            props.onSubmit();
          }
        }}
      />
    </Wrap>
  );
}
