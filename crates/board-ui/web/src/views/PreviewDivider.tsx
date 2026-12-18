import { createSignal, onCleanup, type JSX } from "solid-js";
import { readPreference, writePreference } from "../settings";
import { Divider } from "./Divider";

const key = "fleet-board.attachment-preview-width";

export function PreviewDivider(props: { controls: string }): JSX.Element {
  let host: HTMLElement;
  const saved = readPreference(key).width;
  let width = typeof saved === "number" && Number.isFinite(saved) && saved > 0 ? saved : undefined;
  let height: number | undefined;
  const [wide, setWide] = createSignal(false);
  const [min, setMin] = createSignal(0);
  const [max, setMax] = createSignal(0);
  const [size, setSize] = createSignal(0);

  function resize(value?: number): void {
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

  function setup(parent: HTMLElement, cancel: () => void): void {
    host = parent;
    const measure = (): void => {
      cancel();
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
      delete host.dataset.split;
      host.style.removeProperty("--preview-size");
    });
  }

  return (
    <Divider class="preview-divider" label="Resize preview" controls={props.controls}
      vertical={wide()} min={min()} max={max()} size={size()} setup={setup}
      resize={resize} commit={commit} restore={() => resize(wide() ? width : height)} />
  );
}
