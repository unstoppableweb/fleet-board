import { createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { readPreference, writePreference } from "../settings";
import { navWidth, WIDTH_KEY } from "./navWidth";

export function Divider(props: { controls: string; rail?: boolean }): JSX.Element {
  const rail = props.rail;
  const key = rail ? WIDTH_KEY : "fleet-board.attachment-preview-width";
  const saved = rail ? navWidth(readPreference(key).widthPx, Infinity) : readPreference(key).width;
  let width = typeof saved === "number" && Number.isFinite(saved) && saved > 0 ? saved : undefined;
  let height: number | undefined;
  const [vertical, setVertical] = createSignal(true);
  const [min, setMin] = createSignal(0);
  const [max, setMax] = createSignal(0);
  const [size, setSize] = createSignal(0);
  let handle!: HTMLDivElement;
  let host: HTMLElement;
  let drag: { id: number; offset: number; start: number } | undefined;
  let frame = 0;
  const position = (event: PointerEvent) => (vertical() ? event.clientX : event.clientY) * (rail ? 1 : -1);
  const release = (): void => {
    if (!drag) return;
    cancelAnimationFrame(frame);
    const { id } = drag;
    drag = undefined;
    if (handle.hasPointerCapture(id)) handle.releasePointerCapture(id);
  };
  const cancel = (event?: PointerEvent): void => {
    if (!drag || (event && drag.id !== event.pointerId)) return;
    release();
    resize(vertical() ? width : height);
  };
  function resize(value?: number): void {
    if (rail) {
      const next = navWidth(value, window.innerWidth);
      setSize(next);
      host.style.setProperty("--nav-width", `${next}px`);
    } else {
      const span = vertical() ? host.clientWidth : host.clientHeight;
      const initial = span - 12 - Math.round(span * (vertical() ? 0.48 : 0.56));
      const next = Math.max(min(), Math.min(max(), Math.round(value ?? initial)));
      setSize(next);
      host.style.setProperty("--preview-size", `${next}px`);
    }
  }
  function commit(value?: number): void {
    resize(value);
    const next = value === undefined && !rail ? undefined : size();
    if (vertical()) {
      width = next;
      writePreference(key, rail ? { widthPx: width } : { width });
    } else height = next;
  }
  onMount(() => {
    host = rail ? handle.closest<HTMLElement>(".nav-slot")! : handle.parentElement!;
    const measure = (): void => {
      release();
      if (rail) {
        setMin(200);
        setMax(navWidth(360, window.innerWidth));
      } else {
        const across = host.clientWidth >= 900;
        setVertical(across);
        host.dataset.split = across ? "wide" : "stack";
        setMin(across ? 360 : Math.max(0, Math.round(host.clientHeight * 0.32) - 12));
        setMax(across ? Math.min(960, host.clientWidth - 492) : Math.max(0, Math.round(host.clientHeight * 0.68) - 12));
      }
      resize(vertical() ? width : height);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(rail ? document.documentElement : host);
    onCleanup(() => {
      release();
      observer.disconnect();
      if (rail) host.style.removeProperty("--nav-width");
      else {
        delete host.dataset.split;
        host.style.removeProperty("--preview-size");
      }
    });
  });
  const keyboard = (event: KeyboardEvent): void => {
    if (event.altKey || event.ctrlKey || event.metaKey || event.isComposing || (event.shiftKey && !rail)) return;
    const step = rail ? (event.shiftKey ? 32 : 8) : -16;
    const action = event.key;
    if (drag && action === "Escape" && rail) cancel();
    else if (drag) return;
    else if (action === (vertical() ? "ArrowLeft" : "ArrowUp")) commit(size() - step);
    else if (action === (vertical() ? "ArrowRight" : "ArrowDown")) commit(size() + step);
    else if (action === "Home") commit(min());
    else if (action === "End") commit(max());
    else if (action === "Enter") commit();
    else return;
    event.preventDefault();
    event.stopPropagation();
  };
  return (
    <div ref={handle} class={rail ? "nav-resize" : "preview-divider"} tabIndex={0} role="separator" aria-label={rail ? "Navigation width" : "Resize preview"}
      aria-description="Drag or use arrow keys. Home and End set the limits. Enter or double-click resets."
      aria-controls={props.controls} aria-orientation={vertical() ? "vertical" : "horizontal"}
      aria-valuemin={min()} aria-valuemax={max()} aria-valuenow={size()} aria-valuetext={`${size()} pixels`}
      onKeyDown={keyboard} onDblClick={() => commit()}
      onPointerDown={(event) => {
        if (!event.isPrimary || event.button !== 0 || drag) return;
        handle.focus();
        handle.setPointerCapture(event.pointerId);
        drag = { id: event.pointerId, start: size(), offset: size() - position(event) };
      }}
      onPointerMove={(event) => {
        if (drag?.id !== event.pointerId) return;
        const next = position(event) + drag.offset;
        cancelAnimationFrame(frame);
        frame = requestAnimationFrame(() => resize(next));
      }}
      onPointerUp={(event) => {
        if (drag?.id !== event.pointerId) return;
        const next = position(event) + drag.offset;
        if (next === drag.start) return cancel();
        release();
        commit(next);
      }}
      onPointerCancel={cancel} onLostPointerCapture={cancel}
    />
  );
}
