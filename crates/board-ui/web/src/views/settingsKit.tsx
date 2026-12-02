// Shared pieces of the board settings page (a lazy chunk with
// `BoardSettings.tsx` and `SettingsCatalog.tsx`): the section context, the
// confirmation dialog, the colour field and the swatch.
import { createEffect, createSignal, onCleanup, onMount, Show, type Accessor, type JSX } from "solid-js";
import type { Cursor, ItemKind, MethodName, ParamsOf, ResultOf } from "../api/types";
import type { BoardStore } from "../store/board";
import type { StatusSets } from "../store/statuses";
import type { View } from "./bridge";
import { HEX } from "./context";
import { redactText } from "../safeLinks";
import "./panelStyles";

export const READ_ONLY = "Only board admins can change settings.";
/** Why nothing can be saved while the role is unknown (being read, or its read failed). */
export const ROLE_UNKNOWN = "Your role on this board isn't confirmed yet, so this can't be saved now. Retry above, then save again.";

export interface SettingsCtx {
  store: BoardStore;
  view: View;
  statuses: StatusSets;
  /** The board's id (requests name it, so a rename never breaks them). */
  board(): string;
  /**
   * Whether this viewer may write now: a known admin. An unknown role (being
   * read, or its read failed) may not, but that is not a loss of access
   * (`lost`): open editors and drafts stay, they just can't be saved.
   */
  editable: Accessor<boolean>;
  /**
   * Access is confirmed lost (or never there): a known non-admin or
   * non-member, a demotion, an `admin_required` or `not_a_member` refusal.
   * Open editors and confirmations close and drafts stop counting as unsaved.
   */
  lost: Accessor<boolean>;
  /**
   * Sends a write under one idempotency key per `action` and parameters: a
   * retry of the same change replays the first answer, a different change
   * gets a new key. A refusal calls `fail` with the daemon's message (or
   * handles the session, membership and admin cases) and resolves undefined.
   */
  write<M extends MethodName>(action: string, method: M, params: ParamsOf<M>, fail: (message: string) => void): Promise<ResultOf<M> | undefined>;
  /**
   * Whether a `write`'s answer may be applied: its request was sent in the
   * timeline held now (not before a reset), and it is from the board's store
   * (else the board reloads and it is not applied).
   */
  accept(answer: { cursor: Cursor }): boolean;
  notify(text: string): void;
  /** The daemon keeps former slugs resolving (manifest feature `board.slug_aliases`). */
  aliases: boolean;
  /**
   * Registers a section's unsaved state for the calling component's
   * lifetime: while any is dirty (and access is not lost), leaving the page
   * or the section asks first, and closing the tab warns.
   */
  trackDirty(section: string, dirty: Accessor<boolean>): void;
}

/** A section's busy flag and error line, and `run`, which sets busy around a write (clearing the error first). */
export function busyState(): { busy: Accessor<boolean>; error: Accessor<string | null>; setError: (message: string | null) => void; run: <T>(fn: () => Promise<T>) => Promise<T> } {
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  return {
    busy,
    error,
    setError,
    run: async (fn) => {
      setBusy(true);
      setError(null);
      try {
        return await fn();
      } finally {
        setBusy(false);
      }
    },
  };
}

/**
 * Closes a section's open editors and confirmations as soon as access is
 * confirmed lost (a live demotion, a refusal): no form stays open for a
 * viewer who is no longer an admin. An unknown role (being read again, or a
 * failed read) closes nothing: its drafts wait, unsavable, for Retry. `write`
 * refuses whenever the page is not editable.
 */
export function onReadOnly(ctx: SettingsCtx, close: () => void): void {
  createEffect(() => {
    if (ctx.lost()) close();
  });
}

export const KIND_NAME: Record<ItemKind, string> = { task: "Tasks", project: "Projects" };

const FOCUSABLE = "a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled])";

/**
 * A modal confirmation: focus moves in (to its first field, else Cancel),
 * Tab wraps inside, Escape cancels (not while busy), and focus goes back to
 * what opened it. With `typed`, OK waits until that text is typed.
 */
export function Confirm(props: {
  title: string;
  ok: string;
  /** The secondary button's label (Escape does the same); "Cancel" by default. */
  back?: string;
  /** Text the viewer must type to confirm (compared trimmed and lowercased, as slugs are). */
  typed?: string;
  /** Another condition for OK (a "move items to" choice). */
  ready?: boolean;
  busy: boolean;
  error: string | null;
  confirm: () => void;
  cancel: () => void;
  children: JSX.Element;
}): JSX.Element {
  const [text, setText] = createSignal("");
  let dialog: HTMLFormElement | undefined;
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  onMount(() => (dialog?.querySelector<HTMLElement>("input, select") ?? dialog?.querySelector<HTMLElement>("[data-testid=confirm-cancel]"))?.focus());
  onCleanup(() => {
    if (opener?.isConnected) opener.focus();
  });
  const can = (): boolean => !props.busy && props.ready !== false && (props.typed === undefined || text().trim().toLowerCase() === props.typed);
  const onKeyDown = (e: KeyboardEvent): void => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      if (!props.busy) props.cancel();
    } else if (e.key === "Tab" && dialog !== undefined) {
      const all = [...dialog.querySelectorAll<HTMLElement>(FOCUSABLE)];
      const first = all[0];
      const last = all[all.length - 1];
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        last?.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first?.focus();
      }
    }
  };
  return (
    <div class="dialog-backdrop">
      <form
        ref={dialog}
        class="dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="confirm-title"
        data-testid="confirm"
        onKeyDown={onKeyDown}
        onSubmit={(e) => {
          e.preventDefault();
          if (can()) props.confirm();
        }}
      >
        <h2 id="confirm-title">{redactText(props.title)}</h2>
        {props.children}
        <Show when={props.typed}>
          {(typed) => (
            <label class="create-field">
              <span>
                Type <code>{typed()}</code> to confirm
              </span>
              <input class="editor" data-testid="confirm-input" autocomplete="off" spellcheck={false} value={text()} onInput={(e) => setText(e.currentTarget.value)} />
            </label>
          )}
        </Show>
        <Show when={props.error}>
          <p class="notice error" role="alert" data-testid="confirm-error">
            {redactText(props.error ?? "")}
          </p>
        </Show>
        <div class="editor-actions">
          <span class="spacer" />
          {/* While the write is pending the buttons are aria-disabled, not disabled: focus stays in the dialog. */}
          <button type="button" class="tool" data-testid="confirm-cancel" aria-disabled={props.busy} onClick={() => !props.busy && props.cancel()}>
            {props.back ?? "Cancel"}
          </button>
          <button type="submit" class="primary danger" data-testid="confirm-ok" disabled={!props.busy && !can()} aria-disabled={props.busy}>
            {props.busy ? "Working…" : props.ok}
          </button>
        </div>
      </form>
    </div>
  );
}

/** `#abc` and `#abcd` as `#aabbcc`, `#rrggbbaa` without its alpha: what `<input type=color>` takes. */
function sixDigit(color: string): string {
  const hex = color.slice(1);
  return hex.length <= 4 ? `#${[...hex.slice(0, 3)].map((c) => c + c).join("")}` : `#${hex.slice(0, 6)}`;
}

/** A colour or none: a checkbox and a colour picker (the daemon takes CSS hex). */
export function ColorField(props: { value: string | null; set: (value: string | null) => void; disabled: boolean; testid: string }): JSX.Element {
  const shown = (): string => (props.value !== null && HEX.test(props.value) ? sixDigit(props.value) : "#8a919c");
  return (
    <span class="color-field">
      <label class="setting">
        <input
          type="checkbox"
          data-testid={`${props.testid}-on`}
          disabled={props.disabled}
          checked={props.value !== null}
          onChange={(e) => props.set(e.currentTarget.checked ? shown() : null)}
        />
        <span>Colour</span>
      </label>
      <input
        type="color"
        aria-label="Colour"
        data-testid={props.testid}
        disabled={props.disabled || props.value === null}
        value={shown()}
        onInput={(e) => props.set(e.currentTarget.value)}
      />
    </span>
  );
}

/** A colour dot, its colour set through the CSSOM (agent-written: CSS hex only). */
export function Swatch(props: { color: string | undefined }): JSX.Element {
  return <span class="swatch" aria-hidden="true" classList={{ none: !props.color || !HEX.test(props.color) }} style={props.color && HEX.test(props.color) ? { "--swatch": props.color } : {}} />;
}
