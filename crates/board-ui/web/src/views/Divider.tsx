import { onCleanup, onMount, type JSX } from "solid-js";

export function Divider(props: {
  class: string;
  label: string;
  controls: string;
  vertical: boolean;
  leading?: boolean;
  size: number;
  min: number;
  max: number;
  setup(host: HTMLElement, cancel: () => void): void;
  resize(value: number): void;
  commit(value?: number): void;
  restore(): void;
}): JSX.Element {
  let handle!: HTMLDivElement;
  let drag: { id: number; offset: number; start: number } | undefined;
  let frame = 0;
  const position = (event: PointerEvent) => (props.vertical ? event.clientX : event.clientY) * (props.leading ? 1 : -1);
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
    props.restore();
  };
  onMount(() => props.setup(handle.parentElement!, cancel));
  onCleanup(release);
  const keyboard = (event: KeyboardEvent): void => {
    if (event.altKey || event.ctrlKey || event.metaKey || event.isComposing || (event.shiftKey && !props.leading)) return;
    const step = props.leading ? (event.shiftKey ? 32 : 8) : -16;
    const action = event.key;
    if (drag && action === "Escape" && props.leading) cancel();
    else if (drag) return;
    else if (action === (props.vertical ? "ArrowLeft" : "ArrowUp")) props.commit(props.size - step);
    else if (action === (props.vertical ? "ArrowRight" : "ArrowDown")) props.commit(props.size + step);
    else if (action === "Home") props.commit(props.min);
    else if (action === "End") props.commit(props.max);
    else if (action === "Enter") props.commit();
    else return;
    event.preventDefault();
    event.stopPropagation();
  };
  return (
    <div ref={handle} class={props.class} tabIndex={0} role="separator" aria-label={props.label}
      aria-description="Drag or use arrow keys. Home and End set the limits. Enter or double-click resets."
      aria-controls={props.controls} aria-orientation={props.vertical ? "vertical" : "horizontal"}
      aria-valuemin={props.min} aria-valuemax={props.max} aria-valuenow={props.size} aria-valuetext={`${props.size} pixels`}
      onKeyDown={keyboard} onDblClick={() => props.commit()}
      onPointerDown={(event) => {
        if (!event.isPrimary || event.button !== 0 || drag) return;
        handle.focus();
        handle.setPointerCapture(event.pointerId);
        drag = { id: event.pointerId, start: props.size, offset: props.size - position(event) };
      }}
      onPointerMove={(event) => {
        if (drag?.id !== event.pointerId) return;
        const next = position(event) + drag.offset;
        cancelAnimationFrame(frame);
        frame = requestAnimationFrame(() => props.resize(next));
      }}
      onPointerUp={(event) => {
        if (drag?.id !== event.pointerId) return;
        const next = position(event) + drag.offset;
        if (next === drag.start) return cancel();
        release();
        props.commit(next);
      }}
      onPointerCancel={cancel} onLostPointerCapture={cancel}
    />
  );
}
