// Combobox (docs/design/overlays.md): the one list you search, then pick
// from: a field over menu rows. Typing filters (a static list here, or an
// async source the daemon answers); arrows, Home and End move the current
// row while focus stays in the field (`aria-activedescendant`); Enter or a
// click picks; Esc closes the list, then leaves the field alone. It owns
// the `combobox`, `listbox` and `option` roles and the empty and loading
// states (MenuList). A press on the list never takes focus from the field
// (MenuList, listbox mode), so a pick by pointer leaves the field focused and
// the list closed. Pickers build on it.
import { createSignal, type JSX } from "solid-js";
import { MenuList, type MenuCreate, type MenuItem, type MenuListApi, type MenuSource } from "./Menu";
import { uid } from "./ids";
import { isComposing } from "./layers";
import { Popover } from "./Popover";
import "./field.css";
import "./form-field.css";

export interface ComboboxProps {
  label: string;
  hideLabel?: boolean;
  items: MenuSource;
  onSelect: (item: MenuItem) => void | "keep";
  multiple?: boolean;
  placeholder?: string;
  create?: MenuCreate;
  footer?: (info: { shown: number; total: number; query: string }) => JSX.Element;
  maxItems?: number;
  emptyText?: string;
  size?: "sm" | "md";
  testid?: string;
  /** A controlled field: the caller holds the text (to clear it after a pick, or submit it as typed). */
  value?: () => string;
  onValue?: (text: string) => void;
  maxLength?: number;
  /** Marks the field invalid (`aria-invalid`). */
  invalid?: boolean;
  disabled?: boolean;
  /** Overrides the field's accessible name (the visible label stays). */
  ariaLabel?: string;
}

export function Combobox(props: ComboboxProps): JSX.Element {
  const id = uid("combobox");
  const [own, setOwn] = createSignal("");
  // Controlled when the caller passes `value`; else the field keeps its own text.
  const query = (): string => (props.value ? props.value() : own());
  const setQuery = (text: string): void => {
    if (props.onValue) props.onValue(text);
    else setOwn(text);
  };
  const [open, setOpen] = createSignal(false);
  // The open list's API (a signal, so the ARIA wiring follows the list it names). Its
  // `activeId` reads the list's current row, so `aria-activedescendant` follows every
  // change of it: the arrows, a filter, an async answer that drops the row.
  const [api, setApi] = createSignal<MenuListApi | undefined>(undefined);
  let field: HTMLInputElement | undefined;
  const onKeyDown = (e: KeyboardEvent): void => {
    if (isComposing(e)) return;
    switch (e.key) {
      case "ArrowDown":
      case "ArrowUp":
        if (open()) {
          api()?.move(e.key === "ArrowDown" ? 1 : -1);
          break;
        }
        // A closed list opens on its first row (Down) or its last (Up), never one past it:
        // the new list already makes its first row current, so a move would skip it.
        setOpen(true);
        queueMicrotask(() => api()?.[e.key === "ArrowDown" ? "first" : "last"]());
        break;
      case "Home":
      case "End":
        if (!open()) return;
        api()?.[e.key === "Home" ? "first" : "last"]();
        break;
      case "Enter":
        if (!open() || api()?.pick() !== true) return;
        break;
      case "Escape":
        if (!open()) return;
        setOpen(false);
        break;
      default:
        return;
    }
    e.preventDefault();
    e.stopPropagation();
  };
  return (
    <div class="ui-field">
      <label class="ui-field-label" classList={{ "ui-visually-hidden": props.hideLabel === true }} for={id}>
        {props.label}
      </label>
      <input
        ref={field}
        id={id}
        class="ui-input"
        data-size={props.size ?? "sm"}
        data-testid={props.testid}
        type="text"
        role="combobox"
        aria-autocomplete="list"
        aria-expanded={open()}
        aria-controls={open() ? api()?.listId : undefined}
        aria-activedescendant={open() ? api()?.activeId() : undefined}
        placeholder={props.placeholder}
        maxLength={props.maxLength}
        disabled={props.disabled}
        aria-invalid={props.invalid === true ? true : undefined}
        aria-label={props.ariaLabel}
        value={query()}
        onInput={(e) => {
          setQuery(e.currentTarget.value);
          setOpen(true);
        }}
        onFocus={() => {
          // Too near the bottom for its list: the field comes up first, so the list opens
          // under it and never covers the heading it belongs to.
          const box = field?.getBoundingClientRect();
          if (box !== undefined && window.innerHeight - box.bottom < 240) field?.scrollIntoView({ block: "center" });
          setOpen(true);
        }}
        // Focus leaving the field (Tab, Shift+Tab, a press elsewhere) closes the list; a press
        // on the list never takes focus from the field, so a pick doesn't land here.
        onBlur={() => setOpen(false)}
        onKeyDown={onKeyDown}
      />
      <Popover open={open()} anchor={() => field} matchAnchor onClose={() => setOpen(false)}>
        <MenuList
          items={props.items}
          label={props.label}
          mode="listbox"
          query={query}
          multiple={props.multiple}
          create={props.create}
          footer={props.footer}
          maxItems={props.maxItems}
          emptyText={props.emptyText}
          api={(next) => setApi(() => next)}
          onSelect={props.onSelect}
          onClose={() => setOpen(false)}
        />
      </Popover>
    </div>
  );
}
