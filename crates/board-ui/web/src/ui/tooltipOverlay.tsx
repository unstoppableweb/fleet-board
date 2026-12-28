import { createEffect, createSignal, onCleanup, Show, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import { useLayer } from "./layers";
import { place } from "./place";
import { keyLabel, shortcutKey } from "./shortcuts";
import "./tooltip.css";

export interface TooltipOverlayProps {
  id: string;
  target?: HTMLElement;
  props: { label: string; shortcut?: string; testid?: string; dismissFromPage?: (event: KeyboardEvent, anchor: HTMLElement | undefined) => boolean };
  cancelHide: () => void;
  hide: () => void;
}

export function TooltipOverlay(p: TooltipOverlayProps): JSX.Element {
  const layer = useLayer();
  const [pos, setPos] = createSignal<{ top: number; left: number } | null>(null);
  let tip: HTMLDivElement | undefined;
  createEffect(() => {
    void p.props.label;
    void p.props.shortcut;
    queueMicrotask(() => {
      if (p.target && tip) setPos(place(p.target.getBoundingClientRect(), tip.getBoundingClientRect(), { width: window.innerWidth, height: window.innerHeight }, "bottom-center"));
    });
  });
  const onKey = (e: KeyboardEvent): void => {
    if (e.key !== "Escape") return;
    if (!p.props.dismissFromPage?.(e, p.target)) e.stopPropagation();
    p.hide();
  };
  p.target?.addEventListener("keydown", onKey);
  if (p.props.dismissFromPage) document.addEventListener("keydown", onKey, true);
  onCleanup(() => { p.target?.removeEventListener("keydown", onKey); if (p.props.dismissFromPage) document.removeEventListener("keydown", onKey, true); });
  return (
    <Portal>
      <div ref={tip} id={p.id} role="tooltip" data-testid={p.props.testid} class="ui-tooltip" data-ui-layer={layer}
        data-placed={pos() === null ? undefined : "true"} onPointerEnter={p.cancelHide} onPointerLeave={p.hide}
        style={{ top: `${pos()?.top ?? 0}px`, left: `${pos()?.left ?? 0}px` }}>
        {p.props.label}
        <Show when={p.props.shortcut}>{(key) => <kbd class="ui-tooltip-shortcut">{keyLabel(shortcutKey(key()))}</kbd>}</Show>
      </div>
    </Portal>
  );
}
