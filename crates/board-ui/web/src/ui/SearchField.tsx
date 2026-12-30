// SearchField (docs/design/search.md, "Search fields"): a field that leads
// with the search glyph, on the field's rectangle and `--radius-row`
// corners. With a query, its end shows Clear; without one, its shortcut
// (menus teach shortcuts). Esc clears the query first, then a second Esc
// leaves the field. It filters what is in view; it never says "no results"
// itself (the view does, in place).
import { Show, type JSX } from "solid-js";
import { redactText } from "../safeLinks";
import { IconButton } from "./Button";
import { isComposing } from "./layers";
import { CloseIcon, SearchIcon } from "./icons";
import { uid } from "./ids";
import { keyLabel } from "./shortcuts";
import "./field.css";
import "./search.css";

export interface SearchFieldProps {
  /** The field's accessible name (Search tasks); visually hidden, the placeholder shows it. */
  label: string;
  value: string;
  onInput: (value: string) => void;
  /** `Search {things}` or `Find {thing}`, no ellipsis. */
  placeholder: string;
  /** The key that focuses the field (`/`), shown at its end while empty. */
  shortcut?: string;
  /** Enter in the field (a quick-open, say). */
  onEnter?: () => void;
  maxLength?: number;
  testid?: string;
  ref?: (el: HTMLInputElement) => void;
  normalize?: (value: string) => string;
  readOnly?: boolean;
}

export function SearchField(props: SearchFieldProps): JSX.Element {
  const id = uid("search");
  let input: HTMLInputElement | undefined;
  return (
    <div class="ui-search" role="search">
      <label class="ui-visually-hidden" for={id}>
        {props.label}
      </label>
      <span class="ui-search-glyph" aria-hidden="true">
        <SearchIcon />
      </span>
      <input
        ref={(el) => {
          input = el;
          props.ref?.(el);
        }}
        id={id}
        class="ui-input ui-search-input"
        data-size="sm"
        data-testid={props.testid}
        type="text"
        role="searchbox"
        autocomplete="off"
        spellcheck={false}
        aria-keyshortcuts={props.shortcut}
        placeholder={props.placeholder}
        value={props.value}
        readOnly={props.readOnly}
        onInput={(e) => {
          const field = e.currentTarget;
          const value = props.normalize?.(field.value);
          if (value !== undefined && value !== field.value) field.value = value;
          const limit = props.maxLength ?? 256;
          if (field.value.length > limit) {
            field.value = redactText(redactText(field.value).slice(0, limit));
          }
          props.onInput(field.value);
        }}
        onKeyDown={(e) => {
          if (isComposing(e) || props.readOnly) return;
          if (e.key === "Escape") {
            // Esc clears first (and stops there, so no panel closes under it); then leaves.
            if (props.value !== "") {
              e.preventDefault();
              e.stopPropagation();
              props.onInput("");
            } else input?.blur();
          } else if (e.key === "Enter" && !e.ctrlKey && !e.metaKey && props.onEnter) {
            e.preventDefault();
            props.onEnter();
          }
        }}
      />
      <Show
        when={props.value !== ""}
        fallback={
          <Show when={props.shortcut}>{(key) => <kbd class="ui-search-key" aria-hidden="true">{keyLabel(key())}</kbd>}</Show>
        }
      >
        <IconButton
          class="ui-search-clear"
          size="sm"
          label="Clear search"
          disabled={props.readOnly}
          testid={props.testid ? `${props.testid}-clear` : undefined}
          icon={() => <CloseIcon />}
          onClick={() => {
            props.onInput("");
            input?.focus();
          }}
        />
      </Show>
    </div>
  );
}
