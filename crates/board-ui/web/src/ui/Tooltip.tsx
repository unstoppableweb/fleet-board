// Tooltip (docs/design/overlays.md, interaction.md): a label and, when it
// has one, the shortcut, for an icon-only control or the reason a control
// is disabled. It shows after a short delay on hover and at once on
// keyboard focus, on the tooltip layer; Esc hides it (that press goes no
// further: the popover the control sits in stays open). The pointer can move
// onto it (WCAG 1.4.13). The control is described (`aria-describedby`, a
// hidden copy that always exists) only by what its name doesn't already say:
// an IconButton named "Close" is described by its shortcut alone, or not at
// all. It is never re-labelled.
import { children as resolve, createEffect, createSignal, onCleanup, Show, useContext, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import { uid } from "./ids";
import { place } from "./place";
import { HiddenDialog, useLayer } from "./layers";
import { keyLabel, shortcutKey } from "./shortcuts";
import "./tooltip.css";

export function Tooltip(props: { label: string; shortcut?: string; testid?: string; dismissFromPage?: boolean; children: JSX.Element }): JSX.Element {
  const id = uid("tooltip");
  const descId = `${id}-description`;
  // A child of the layer the control sits in: the pointer can rest on the tooltip, and a
  // press there must not count as outside the popover under it.
  const layer = useLayer();
  const hidden = useContext(HiddenDialog);
  const [shown, setShown] = createSignal(false);
  const [pos, setPos] = createSignal<{ top: number; left: number } | null>(null);
  let timer = 0;
  let target: HTMLElement | undefined;
  let tip: HTMLDivElement | undefined;
  const resolved = resolve(() => props.children);
  const show = (delay: number): void => {
    clearTimeout(timer);
    if (hidden?.()) return;
    timer = window.setTimeout(() => {
      if (hidden?.()) return;
      setShown(true);
      queueMicrotask(() => {
        if (!shown() || target === undefined || tip === undefined) return;
        const r = target.getBoundingClientRect();
        const box = tip.getBoundingClientRect();
        setPos(place({ top: r.top, left: r.left, width: r.width, height: r.height }, { width: box.width, height: box.height }, { width: window.innerWidth, height: window.innerHeight }, "bottom-center"));
      });
    }, delay);
  };
  const hide = (): void => {
    clearTimeout(timer);
    setShown(false);
    setPos(null);
  };
  if (hidden) createEffect(() => { if (hidden()) hide(); });
  // Leaving the control hides it after a moment, so the pointer can cross onto the tooltip.
  const hideSoon = (): void => {
    clearTimeout(timer);
    timer = window.setTimeout(hide, 120);
  };
  const onKey = (e: KeyboardEvent): void => {
    if (e.key !== "Escape" || !shown()) return;
    // An unrelated editor or overlay owns its own key.
    if (e.target === target || !(e.target instanceof Element &&
      e.target.closest("[data-ui-layer], [role=dialog], [role=alertdialog], [data-draft], [aria-expanded=true], input, textarea, select, [contenteditable]"))) e.stopPropagation();
    hide();
  };
  createEffect(() => {
    if (!props.dismissFromPage || !shown()) return;
    document.addEventListener("keydown", onKey, true);
    onCleanup(() => document.removeEventListener("keydown", onKey, true));
  });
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
    el.addEventListener("keydown", onKey);
  }
  onCleanup(() => clearTimeout(timer));
  return (
    <>
      {el}
      <span id={descId} hidden>
        {description()}
      </span>
      <Show when={shown() && !hidden?.()}>
        <Portal>
          <div
            ref={tip}
            id={id}
            role="tooltip"
            data-testid={props.testid}
            class="ui-tooltip"
            data-ui-layer={layer}
            data-placed={pos() === null ? undefined : "true"}
            onPointerEnter={() => clearTimeout(timer)}
            onPointerLeave={hide}
            // A run-time position (docs/design/lint.md allows it).
            style={{ top: `${pos()?.top ?? 0}px`, left: `${pos()?.left ?? 0}px` }}
          >
            {props.label}
            <Show when={props.shortcut}>{(key) => <kbd class="ui-tooltip-shortcut">{keyLabel(shortcutKey(key()))}</kbd>}</Show>
          </div>
        </Portal>
      </Show>
    </>
  );
}
