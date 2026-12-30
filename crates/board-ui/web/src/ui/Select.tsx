// Select (docs/design/forms.md): drawn by the app, not the browser. A field
// trigger with a chevron opens the app's Menu with a check on the chosen
// row; it matches the height of the fields and buttons beside it. Keyboard:
// Enter, Space or Down opens on the chosen row; the Menu does the rest.
// With nothing chosen the trigger shows its placeholder in --fg-tertiary
// (`data-empty`); the placeholder is never the field's accessible value.
// `SelectMany` is the same trigger over checkbox rows (several choices, the
// menu stays open while picking): for example, the create form's labels.
import { createSignal, Show, type JSX } from "solid-js";
import { ChevronDownIcon } from "./icons";
import { uid } from "./ids";
import { Menu, type MenuProps } from "./Menu";
import "./field.css";
import "./select.css";

export interface SelectOption {
  value: string;
  label: string;
  icon?: () => JSX.Element;
}

type SelectMenuProps = Pick<MenuProps, "open" | "onOpenChange" | "anchor" | "returnFocus" | "label">;

interface TriggerProps {
  label: string;
  hideLabel?: boolean;
  /** What the trigger shows; undefined: nothing is chosen (the placeholder shows). */
  value: string | undefined;
  icon?: () => JSX.Element;
  placeholder?: string;
  size?: "sm" | "md";
  disabled?: boolean;
  testid?: string;
  menu: (props: SelectMenuProps) => JSX.Element;
}

export function SelectTrigger(props: TriggerProps): JSX.Element {
  const id = uid("select");
  const [open, setOpen] = createSignal(false);
  let trigger: HTMLButtonElement | undefined;
  const empty = (): boolean => props.value === undefined;
  return (
    <div class="ui-field">
      <span class="ui-field-label" classList={{ "ui-visually-hidden": props.hideLabel === true }} id={`${id}-label`}>
        {props.label}
      </span>
      <button
        ref={trigger}
        type="button"
        class="ui-input ui-select"
        data-size={props.size ?? "sm"}
        data-testid={props.testid}
        data-empty={empty() ? "" : undefined}
        disabled={props.disabled}
        aria-haspopup="menu"
        aria-expanded={open()}
        aria-labelledby={empty() ? `${id}-label` : `${id}-label ${id}-value`}
        onClick={() => setOpen(!open())}
        onKeyDown={(e) => {
          // Plain Enter only: Mod+Enter belongs to the form (it submits a dialog).
          if ((e.key === "ArrowDown" || (e.key === "Enter" && !e.ctrlKey && !e.metaKey) || e.key === " ") && !open()) {
            e.preventDefault();
            setOpen(true);
          }
        }}
      >
        <Show when={props.icon}>{(icon) => icon()()}</Show>
        <span class="ui-select-value" id={`${id}-value`}>
          {props.value ?? props.placeholder ?? "Choose"}
        </span>
        <ChevronDownIcon />
      </button>
      {props.menu({ get open() { return open(); }, get label() { return props.label; },
        onOpenChange: setOpen, anchor: () => trigger, returnFocus: () => trigger })}
    </div>
  );
}

function Trigger(props: Omit<TriggerProps, "menu"> & Pick<MenuProps, "items" | "onSelect">): JSX.Element {
  return <SelectTrigger {...props} menu={(state) => <Menu {...state} items={props.items} filter="type"
    autoFocus="checked" onSelect={props.onSelect} />} />;
}

export function Select(props: { label: string; hideLabel?: boolean; options: readonly SelectOption[]; value: string; onChange: (value: string) => void; placeholder?: string; size?: "sm" | "md"; disabled?: boolean; testid?: string }): JSX.Element {
  const chosen = (): SelectOption | undefined => props.options.find((option) => option.value === props.value);
  return (
    <Trigger
      label={props.label}
      hideLabel={props.hideLabel}
      value={chosen()?.label}
      icon={chosen()?.icon}
      placeholder={props.placeholder}
      size={props.size}
      disabled={props.disabled}
      testid={props.testid}
      items={props.options.map((option) => ({ id: option.value, label: option.label, kind: "radio", checked: option.value === props.value, icon: option.icon }))}
      onSelect={(item) => props.onChange(item.id)}
    />
  );
}

export interface SelectManyOption extends SelectOption {
  /** Extra text the menu's filter matches (a handle). */
  keywords?: string;
  /** The row's `data-testid` and `data-*` attributes. */
  testid?: string;
  data?: Record<string, string>;
}

/** Several choices: the trigger lists the chosen labels; each pick toggles one (the menu stays open). */
export function SelectMany(props: { label: string; hideLabel?: boolean; options: readonly SelectManyOption[]; values: readonly string[]; onToggle: (value: string) => void; placeholder?: string; size?: "sm" | "md"; disabled?: boolean; testid?: string }): JSX.Element {
  const chosen = (): string | undefined => {
    const labels = props.options.filter((option) => props.values.includes(option.value)).map((option) => option.label);
    return labels.length > 0 ? labels.join(", ") : undefined;
  };
  return (
    <Trigger
      label={props.label}
      hideLabel={props.hideLabel}
      value={chosen()}
      placeholder={props.placeholder}
      size={props.size}
      disabled={props.disabled}
      testid={props.testid}
      items={props.options.map((option) => ({ id: option.value, label: option.label, keywords: option.keywords, kind: "checkbox", checked: props.values.includes(option.value), icon: option.icon, title: option.label, testid: option.testid, data: option.data }))}
      onSelect={(item) => {
        props.onToggle(item.id);
        return "keep";
      }}
    />
  );
}
