import { createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { readPreference, writePreference } from "../settings";

const key = "fleet-board.attachment-preview-width";

export function PreviewDivider(props: { controls: string }): JSX.Element {
  let handle!: HTMLDivElement;
  const saved = readPreference(key).width;
  let width = typeof saved === "number" && Number.isFinite(saved) && saved > 0 ? saved : undefined;
  let height: number | undefined;
  const [wide, setWide] = createSignal(false);
  const [min, setMin] = createSignal(0);
  const [max, setMax] = createSignal(0);
  const [size, setSize] = createSignal(0);
  let drag: { id: number; offset: number; start: number } | undefined;

  function resize(value?: number): void {
    const host = handle.parentElement!;
    const span = wide() ? host.clientWidth : host.clientHeight;
    const initial = span - 12 - Math.round(span * (wide() ? 0.48 : 0.56));
    const next = Math.max(min(), Math.min(max(), Math.round(value ?? initial)));
    setSize(next);
    host.style.setProperty("--preview-size", `${next}px`);
  }

  function commit(value?: number): void {
    resize(value);
    if (wide()) {
      width = value === undefined ? undefined : size();
      writePreference(key, { width });
    } else height = value === undefined ? undefined : size();
  }

  function release(): void {
    if (!drag) return;
    const { id } = drag;
    drag = undefined;
    if (handle.hasPointerCapture(id)) handle.releasePointerCapture(id);
  }

  onMount(() => {
    const host = handle.parentElement!;
    const measure = (): void => {
      release();
      const across = host.clientWidth >= 900;
      setWide(across);
      host.dataset.split = across ? "wide" : "stack";
      setMin(across ? 360 : Math.max(0, Math.round(host.clientHeight * 0.32) - 12));
      setMax(across ? Math.min(960, host.clientWidth - 492) : Math.max(0, Math.round(host.clientHeight * 0.68) - 12));
      resize(across ? width : height);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(host);
    onCleanup(() => {
      observer.disconnect();
      release();
      delete host.dataset.split;
      host.style.removeProperty("--preview-size");
    });
  });

  const position = (event: PointerEvent) => wide() ? event.clientX : event.clientY;
  const cancel = (event: PointerEvent): void => {
    if (drag?.id !== event.pointerId) return;
    release();
    resize(wide() ? width : height);
  };
  const keyboard = (event: KeyboardEvent): void => {
    if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.isComposing || drag) return;
    const action = event.key;
    let next: number | undefined;
    if (action === (wide() ? "ArrowLeft" : "ArrowUp")) next = size() + 16;
    else if (action === (wide() ? "ArrowRight" : "ArrowDown")) next = size() - 16;
    else if (action === "Home") next = min();
    else if (action === "End") next = max();
    else if (action !== "Enter") return;
    event.preventDefault();
    commit(next);
  };

  return (
    <div
      ref={handle}
      class="preview-divider"
      tabIndex={0}
      role="separator"
      aria-label="Resize preview"
      aria-description="Drag or use arrow keys. Home and End set the limits. Enter or double-click resets."
      aria-controls={props.controls}
      aria-orientation={wide() ? "vertical" : "horizontal"}
      aria-valuemin={min()}
      aria-valuemax={max()}
      aria-valuenow={size()}
      aria-valuetext={`${size()} pixels`}
      onKeyDown={keyboard}
      onDblClick={() => commit()}
      onPointerDown={event => {
        if (!event.isPrimary || event.button !== 0 || drag) return;
        handle.setPointerCapture(event.pointerId);
        drag = { id: event.pointerId, offset: position(event) + size(), start: size() };
      }}
      onPointerMove={event => {
        if (drag?.id === event.pointerId) resize(drag.offset - position(event));
      }}
      onPointerUp={event => {
        if (drag?.id !== event.pointerId) return;
        const next = drag.offset - position(event);
        if (next !== drag.start) commit(next);
        else resize(next);
        release();
      }}
      onPointerCancel={cancel}
      onLostPointerCapture={cancel}
    />
  );
}
