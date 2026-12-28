// Tooltip (docs/design/overlays.md, interaction.md): a label and, when it
// has one, the shortcut, for an icon-only control or the reason a control
// is disabled. It shows after a short delay on hover and at once on
// keyboard focus, on the tooltip layer; Esc hides it (that press goes no
// further: the popover the control sits in stays open). The pointer can move
// onto it (WCAG 1.4.13). The control is described (`aria-describedby`, a
// hidden copy that always exists) only by what its name doesn't already say:
// an IconButton named "Close" is described by its shortcut alone, or not at
// all. It is never re-labelled.
import { children as resolve, createEffect, createSignal, onCleanup, Show, untrack, useContext, type Component, type JSX } from "solid-js";
import { uid } from "./ids";
import { HiddenDialog } from "./layers";
import { keyLabel, shortcutKey } from "./shortcuts";
import type { TooltipOverlayProps } from "./tooltipOverlay";

type Overlay = Component<TooltipOverlayProps>;
let loaded: Overlay | undefined;
let pending: Promise<Overlay> | undefined;
const load = (): Promise<Overlay> => loaded ? Promise.resolve(loaded) : (pending ??= import("./tooltipOverlay").then((m) => (loaded = m.TooltipOverlay), (e: unknown) => { pending = undefined; throw e; }));

export function Tooltip(props: { label: string; shortcut?: string; testid?: string; dismissFromPage?: (event: KeyboardEvent, anchor: HTMLElement | undefined) => boolean; children: JSX.Element }): JSX.Element {
  const id = uid("tooltip");
  const descId = `${id}-description`;
  const hidden = useContext(HiddenDialog);
  const [shown, setShown] = createSignal(false);
  const [view, setView] = createSignal<Overlay | undefined>(loaded);
  let timer = 0;
  let alive = true;
  let queued = false;
  let target: HTMLElement | undefined;
  const resolved = resolve(() => props.children);
  const onPendingEscape = (e: KeyboardEvent): void => {
    if (e.key === "Escape" && (!shown() || !view())) hide();
  };
  const clearPendingEscape = (): void => {
    if (!queued) return;
    queued = false;
    document.removeEventListener("keydown", onPendingEscape, true);
  };
  const show = (delay: number): void => {
    clearTimeout(timer);
    if (hidden?.()) return;
    if (!queued) {
      queued = true;
      document.addEventListener("keydown", onPendingEscape, true);
    }
    if (!view()) { if (loaded) setView(() => loaded); else void load().then((c) => { if (alive) setView(() => c); }, () => undefined); }
    timer = window.setTimeout(() => { if (!hidden?.()) setShown(true); }, delay);
  };
  const hide = (): void => {
    clearPendingEscape();
    clearTimeout(timer);
    setShown(false);
  };
  if (hidden) createEffect(() => { if (hidden()) hide(); });
  // Leaving the control hides it after a moment, so the pointer can cross onto the tooltip.
  const hideSoon = (): void => {
    clearTimeout(timer);
    timer = window.setTimeout(hide, 120);
  };
  const el = resolved();
  const shortcutText = (): string => (props.shortcut === undefined ? "" : keyLabel(shortcutKey(props.shortcut)));
  // What the tooltip adds to the control's name: its text unless that is the name, and the shortcut.
  const description = (): string => {
    if (!(el instanceof HTMLElement)) return "";
    const name = (el.getAttribute("aria-label") ?? el.textContent ?? "").trim();
    return [props.label.trim() === name ? "" : props.label, shortcutText()].filter(Boolean).join(" ");
  };
  if (el instanceof HTMLElement) {
    target = el;
    createEffect(() => {
      if (description() === "") el.removeAttribute("aria-describedby");
      else el.setAttribute("aria-describedby", descId);
    });
    el.addEventListener("pointerenter", () => show(500));
    el.addEventListener("pointerleave", hideSoon);
    el.addEventListener("focus", () => el.matches(":focus-visible") && show(0));
    el.addEventListener("blur", hide);
  }
  onCleanup(() => { clearPendingEscape(); alive = false; clearTimeout(timer); });
  return (
    <>
      {el}
      <span id={descId} hidden>
        {description()}
      </span>
      <Show when={shown() && !hidden?.() ? view() : undefined}>
        {(Overlay) => untrack(() => Overlay()({ id, target, props, cancelHide: () => clearTimeout(timer), hide }))}
      </Show>
    </>
  );
}
