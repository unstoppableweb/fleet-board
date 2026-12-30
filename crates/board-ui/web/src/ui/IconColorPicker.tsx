import { createEffect, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { EntityIcon } from "./EntityIcon";
import drawings from "./entityDrawings";
import { Popover, type PopoverProps } from "./Popover";
import "./icon-color-picker.css";

export interface Appearance {
  icon?: string;
  color?: string;
}

interface Props {
  value: Appearance;
  anchor: HTMLElement;
  placement?: PopoverProps["placement"];
  fallback: string;
  busy: boolean;
  onPick(patch: Appearance): (() => void) | undefined;
  onClose(): void;
  onInvalid(bad: boolean): void;
}

const { presets, setDrawings } = EntityIcon.choices;
const iconNames = ["kanban", ...EntityIcon.choices.iconNames];
setDrawings(drawings);

const words = (name: string) => name.replaceAll("-", " ");
const colorNames = "Gray Red Orange Yellow Green Teal Blue Indigo Pink".split(" ");
const groups = "Work Technology Nature Symbols".split(" ");
const fallbackColor = "#3976cb";
type HSV = [hue: number, saturation: number, brightness: number];

function parseHex(text: string): string | undefined {
  const hex = text.trim().toLowerCase();
  if (!/^#(?:[0-9a-f]{3}){1,2}$/.test(hex)) return;
  return hex.length === 7 ? hex : hex.replace(/[0-9a-f]/g, "$&$&");
}

function toHSV(hex: string): HSV {
  const rgb = parseInt(hex.slice(1), 16);
  const r = rgb >> 16;
  const g = (rgb >> 8) & 255;
  const b = rgb & 255;
  const v = Math.max(r, g, b);
  const d = v - Math.min(r, g, b);
  const h = v === r ? g - b : v === g ? b - r + 2 * d : r - g + 4 * d;
  return [d ? Math.round(h * 60 / d + 360) % 360 : 0, d / (v || 1), v / 255];
}

function toHex([h, s, v]: HSV): string {
  return "#" + [5, 3, 1].map((n) => {
    const k = (n + h / 60) % 6;
    return Math.round((v - v * s * Math.max(0, Math.min(k, 4 - k, 1))) * 255).toString(16).padStart(2, "0");
  }).join("");
}

const clamp = (value: number) => Math.min(1, Math.max(0, value));
const arrows: Record<string, [number, number]> = {
  ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1],
};
const arrow = (event: KeyboardEvent) => {
  const delta = arrows[event.key];
  if (delta) event.preventDefault();
  return delta;
};

export default function IconColorPicker(props: Props): JSX.Element {
  const [search, setSearch] = createSignal("");
  const [custom, setCustom] = createSignal(false);
  const [hex, setHex] = createSignal<string>();
  const [plane, setPlane] = createSignal<HSV>();
  const color = () => props.value.color;
  const invalid = () => hex() !== undefined && !parseHex(hex()!);
  const shorthand = () => hex()?.trim().length === 4 && !invalid();
  createEffect(() => { props.onInvalid(custom() && invalid()); onCleanup(() => props.onInvalid(false)); });
  const hsv = () => plane() ?? toHSV(color() ?? fallbackColor);

  let undoHex: (() => void) | undefined;
  const selectColor = (text?: string) => {
    undoHex = undefined;
    setHex(text);
    const color = parseHex(text ?? "");
    if (text !== undefined && !color) return;
    setPlane(undefined);
    return props.onPick(text === undefined ? { icon: undefined, color } : { color });
  };
  const selectHSV = (value: HSV) => {
    if (props.busy) return;
    setPlane(value);
    setHex(undefined);
    props.onPick({ color: toHex(value) });
  };
  const matches = () => {
    const query = words(search().trim().toLowerCase());
    return groups.map((name, index) => [
      name,
      iconNames.slice(index * 15, index * 15 + 15).filter((icon) => words(icon).includes(query)),
    ] as const).filter((group) => group[1].length);
  };

  const choices = (group: string, values: readonly string[], swatches?: boolean) => (
    <div class={swatches ? "appearance-choices appearance-colors" : "appearance-choices"} role="group" aria-label={group} onFocusIn={(event) => {
      const previous = event.currentTarget.querySelector<HTMLElement>('[tabindex="0"]');
      if (previous) previous.tabIndex = -1;
      (event.target as HTMLElement).tabIndex = 0;
    }} onKeyDown={(event) => {
      const delta = arrow(event);
      if (!delta) return;
      const grid = event.currentTarget;
      const columns = getComputedStyle(grid).gridTemplateColumns.split(" ").length;
      const next = [...grid.children].indexOf(event.target as Element) + delta[0] + delta[1] * columns;
      (grid.children[next] as HTMLElement | undefined)?.focus();
    }}>
      {values.map((value, index) => {
        const name = swatches ? colorNames[index] : words(value[0]!.toUpperCase() + value.slice(1));
        return <button type="button" class="ui-button ui-icon-button" data-variant="ghost"
          aria-label={name} title={name} aria-pressed={(swatches ? color() : props.value.icon ?? "kanban") === value} disabled={props.busy}
          tabIndex={index === 0 ? 0 : -1}
          style={{ "--swatch-color": swatches ? value : undefined }}
          onClick={() => swatches ? selectColor(value) : props.onPick({ icon: value })}
        >
          {!swatches && <EntityIcon icon={value} color={color()} size={20} fallback={props.fallback} />}
        </button>;
      })}
      {swatches && <button type="button" class="ui-button ui-icon-button" data-variant="ghost"
        title="Custom color" aria-label="Custom color" aria-expanded={custom()}
        tabIndex={-1} onClick={() => setCustom(!custom())}>+</button>}
    </div>
  );

  return <Popover
    open anchor={() => props.anchor} opener={props.anchor} placement={props.placement} role="dialog" label="Board icon and color"
    class="appearance-picker" onClose={props.onClose}
  >
    <div class="appearance-scroll">
      <label><span class="sr-only">Search icons</span>
        <input class="editor" type="search" placeholder="Search icons…" onInput={(event) => setSearch(event.currentTarget.value)} />
      </label>
      {choices("Preset colors", presets, true)}
      <Show when={custom()}>
        <div class="appearance-custom">
          <button
            type="button" class="appearance-plane" aria-label="Saturation and brightness"
            aria-description="Use arrow keys to adjust." disabled={props.busy}
            style={{
              "--picker-plane": `linear-gradient(transparent,#000),linear-gradient(90deg,#fff,transparent),hsl(${hsv()[0]} 100% 50%)`,
            }}
            onPointerDown={pickPoint}
            onPointerMove={pickPoint}
            onKeyDown={(event) => {
              const delta = arrow(event);
              if (!delta) return;
              const [h, s, v] = hsv();
              selectHSV([h, clamp(s + delta[0] / 100), clamp(v - delta[1] / 100)]);
            }}
          />
          <label>Hue <input type="range" min="0" max="359" value={hsv()[0]} disabled={props.busy}
            onInput={(event) => selectHSV([event.currentTarget.valueAsNumber, hsv()[1], hsv()[2]])} /></label>
          <label>Hex
            <input class="editor" value={hex() ?? color() ?? fallbackColor} readOnly={props.busy} aria-invalid={invalid()} aria-describedby={invalid() ? "appearance-invalid" : shorthand() ? "appearance-hex-hint" : undefined}
              onInput={(event) => {
                const value = event.currentTarget.value;
                undoHex?.();
                undoHex = undefined;
                if (value.trim().length === 7) undoHex = selectColor(value);
                else setHex(value);
              }} onChange={(event) => selectColor(event.currentTarget.value)} onKeyDown={(event) => { if (event.key === "Enter") selectColor(event.currentTarget.value); }} />
          </label>
          <Show when={invalid()}><p id="appearance-invalid" class="notice error" role="alert">Enter a color like #3976cb.</p></Show>
          <Show when={shorthand()}><p id="appearance-hex-hint" class="muted" role="status">Enter or Tab applies three-digit colors.</p></Show>
        </div>
      </Show>
      <For each={matches()} fallback={<p role="status">No matching icons.</p>}>{([name, icons]) => [
        <div class="muted">{name}</div>,
        choices(name, icons),
      ]}</For>
    </div>
    <div class="editor-actions">
      <button type="button" class="ui-button" data-variant="ghost" data-size="sm" disabled={props.busy} onClick={() => selectColor()}>Reset</button>
      <span class="spacer" />
      <button type="button" class="ui-button" data-size="sm" onClick={() => props.onClose()}>Close</button>
    </div>
  </Popover>;

  function pickPoint(event: PointerEvent & { currentTarget: HTMLButtonElement }) {
    if (event.type === "pointermove" && event.buttons !== 1) return;
    if (event.type === "pointerdown") event.currentTarget.setPointerCapture(event.pointerId);
    const { clientWidth, clientHeight } = event.currentTarget;
    selectHSV([hsv()[0], clamp(event.offsetX / clientWidth), clamp(1 - event.offsetY / clientHeight)]);
  }
}
